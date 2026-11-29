import {
  Activity,
  AlertTriangle,
  ArrowDown,
  ArrowLeft,
  ArrowUp,
  CheckCircle2,
  ChevronDown,
  ChevronsUp,
  ChevronUp,
  Clock,
  CornerDownLeft,
  Cpu,
  Database,
  Eye,
  ListOrdered,
  Lock,
  OctagonX,
  Pencil,
  Play,
  RefreshCw,
  RotateCcw,
  Search,
  Send,
  ShieldAlert,
  SquareTerminal,
  Trash2,
  Wrench,
  X,
} from "lucide-react";
import { useCallback, useEffect, useMemo, useRef, useState } from "react";

import {
  agentSnapshotUrl,
  buildQueueDispatchRequest,
  buildSendKeysAction,
  buildSendTextAction,
  computeReorderTargetBeforeId,
  DEFAULT_AGENT_EVENTS_LIMIT,
  DEFAULT_QUEUE_LIST_LIMIT,
  defaultSendPolicyMode,
  describeAgentHealth,
  describeFusedEvent,
  describeQueueLease,
  describeQueueMode,
  describeQueueStatus,
  describeSessionDiscovery,
  evaluateActionCapabilities,
  eventsDataFromState,
  formatRssKib,
  formatTokenCount,
  generateQueueIdempotencyKey,
  isGuardedPolicyMode,
  isValidScreenGuard,
  MAX_QUEUE_KEY_BYTES,
  MAX_QUEUE_TEXT_BYTES,
  parseKeyChordList,
  parseStyledLine,
  queueListFromState,
  reduceAction,
  reduceAgentEvents,
  reduceAgentQueue,
  reduceDiscovery,
  reduceEventsSync,
  reduceQueueMutation,
  reduceSnapshot,
  snapshotFromState,
  validateQueueKey,
  visibleAgentsForRole,
  type ActionSubmissionState,
  type AgentDiscoveryState,
  type AgentEventsLoadState,
  type AgentQueueItem,
  type AgentQueueLoadState,
  type AgentQueueMode,
  type AgentStatus,
  type AnsiColorTone,
  type DiscoveredTerminal,
  type EventsSyncState,
  type QueueGuardOption,
  type QueueMutationState,
  type SendPolicyMode,
  type SnapshotFidelity,
  type SnapshotLoadState,
  type StyledSpan,
  type TerminalLiveState,
  type TuiAction,
  type TuiActionOutcome,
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
import { pageHidden } from "../../validated";
import type { SessionRole } from "../../token.ts";
import { Button, Card, CardHeader, EmptyState, FOCUS_RING, FOCUS_RING_INSET, PageHeader, chip, cx, tr, useLocale } from "../ui";
import { Badge, type BadgeTone } from "../ui/badge";

const DISCOVERY_POLL_MS = 3_000;
const SNAPSHOT_POLL_MS = 2_000;
const EVENTS_POLL_MS = 2_000;
const QUEUE_POLL_MS = 2_500;
const QUEUE_MODES: readonly AgentQueueMode[] = ["auto", "steer", "queue", "interrupt"];
const QUICK_CHORDS = [
  "up",
  "down",
  "left",
  "right",
  "enter",
  "esc",
  "tab",
  "shift+tab",
  "y",
  "n",
  "1",
  "2",
  "3",
  "4",
] as const;

const SEND_POLICY_OPTIONS: ReadonlyArray<{
  mode: SendPolicyMode;
  label: string;
  hint: string;
}> = [
  {
    mode: "only_if_guard",
    label: "仅画面未变 (only_if)",
    hint: "附带当前 ScreenGuard，若屏幕变化返回 409 冲突",
  },
  {
    mode: "only_if_guard_idle",
    label: "画面未变 + Idle",
    hint: "同时校验 ScreenGuard 与 agent_status == idle",
  },
  {
    mode: "only_if_guard_working",
    label: "画面未变 + Working",
    hint: "同时校验 ScreenGuard 与 agent_status == working",
  },
  {
    mode: "when_unblocked",
    label: "非阻塞时发送",
    hint: "agent_status != blocked 时投递（PlainTextOnly 可用）",
  },
  {
    mode: "only_if_idle",
    label: "仅 Idle 时发送",
    hint: "要求 agent_status == idle（不校验选区 guard）",
  },
  {
    mode: "only_if_working",
    label: "仅 Working 时发送",
    hint: "要求 agent_status == working（不校验选区 guard）",
  },
  {
    mode: "force_even_if_blocked",
    label: "强制发送 (force)",
    hint: "即使处于 blocked 状态仍强制注入并回车",
  },
];

type OriginFilter = "all" | "spawn_managed" | "external";

interface AgentsConsoleViewProps {
  role: SessionRole;
  selectedAddress: string | null;
  onSelectAddress: (address: string | null) => void;
}

function agentStatusBadge(status: AgentStatus): { label: string; tone: BadgeTone } {
  switch (status) {
    case "working":
      return { label: "working", tone: "info" };
    case "blocked":
      return { label: "blocked", tone: "warning" };
    case "idle":
      return { label: "idle", tone: "success" };
    case "unknown":
      return { label: "unknown", tone: "neutral" };
  }
}

function liveStateLabel(liveState: TerminalLiveState): {
  label: string;
  tone: BadgeTone;
  detail: string;
} {
  if (liveState.state === "live") {
    return {
      label: liveState.pid !== null ? `Live · PID ${liveState.pid}` : "Live",
      tone: "success",
      detail: liveState.pid !== null ? `pid=${liveState.pid}` : "running",
    };
  }
  const cause = liveState.cause;
  if (cause.kind === "code") {
    return { label: `Exited (${cause.code})`, tone: "danger", detail: `exit code ${cause.code}` };
  }
  if (cause.kind === "signal") {
    return { label: `Signal ${cause.signal}`, tone: "danger", detail: `signal ${cause.signal}` };
  }
  return {
    label: cause.reason ? `Lost (${cause.reason})` : "Exited",
    tone: "neutral",
    detail: cause.reason ?? "exited",
  };
}

function readModeText(fidelity: Extract<SnapshotFidelity, { fidelity: "plain_text_only" }>): string {
  switch (fidelity.read_mode.mode) {
    case "screen":
      return "screen";
    case "history":
      return "history";
    case "stitched":
      return "stitched";
    case "other":
      return `other:${fidelity.read_mode.detail}`;
  }
}

function spanToneClass(tone: AnsiColorTone | null, isBg: boolean): string {
  if (!tone) return "";
  if (isBg) {
    switch (tone) {
      case "danger":
        return "bg-fail-tint";
      case "success":
        return "bg-ok-tint";
      case "warning":
        return "bg-wait-tint";
      case "info":
      case "accent":
        return "bg-info-tint";
      case "purple":
        return "bg-judge-tint";
      case "muted":
      case "bright":
        return "bg-white/10";
    }
  }
  switch (tone) {
    case "danger":
      return "text-destructive";
    case "success":
      return "text-success";
    case "warning":
      return "text-warning";
    case "info":
    case "accent":
      return "text-info";
    case "purple":
      return "text-jev";
    case "muted":
      return "text-faint-foreground";
    case "bright":
      return "text-foreground";
  }
}

function spanClassName(span: StyledSpan): string {
  if (span.inverse) {
    return cx(
      "rounded-[2px] bg-white px-0.5 font-semibold text-black",
      span.underline && "underline",
    );
  }
  return cx(
    span.bold && "font-semibold",
    span.dim && "opacity-70",
    span.underline && "underline",
    spanToneClass(span.fg, false),
    spanToneClass(span.bg, true),
  );
}

function formatActionOutcome(outcome: TuiActionOutcome): string {
  switch (outcome.outcome_kind) {
    case "text_sent":
      return `已发送文本：turn=${outcome.turn}${outcome.status ? ` · status=${outcome.status}` : ""}${outcome.started === true ? " · 新回合已启动" : ""}`;
    case "keys_sent":
      return `已发送按键序列：turn=${outcome.turn}${outcome.status ? ` · status=${outcome.status}` : ""}`;
    case "interrupted":
      return `已发送中断（${outcome.key_sent ?? "default"}）：outcome=${outcome.outcome.outcome === "other" ? outcome.outcome.raw : outcome.outcome.outcome}`;
    case "waited": {
      const reason =
        outcome.reason.kind === "other" ? outcome.reason.raw : outcome.reason.kind;
      return `等待结束（${outcome.terminal}）：reason=${reason} · turn=${outcome.turn}`;
    }
  }
}

function describePolicy(mode: SendPolicyMode): string {
  return SEND_POLICY_OPTIONS.find((opt) => opt.mode === mode)?.hint ?? "";
}

const utf8Encoder = new TextEncoder();
function utf8ByteLength(text: string): number {
  return utf8Encoder.encode(text).byteLength;
}

function matchesSearch(agent: DiscoveredTerminal, query: string): boolean {
  const needle = query.trim().toLowerCase();
  if (!needle) return true;
  const hay = [
    agent.address,
    agent.name ?? "",
    agent.title,
    agent.machine ?? "",
    agent.agent ?? "",
    agent.cwd,
    agent.telemetry?.active_command ?? "",
    agent.session?.native_session_id ?? "",
    agent.origin.kind === "spawn_managed" ? agent.origin.owner_session : "external",
  ]
    .join(" ")
    .toLowerCase();
  return hay.includes(needle);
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
  const [mobileDetailOpen, setMobileDetailOpen] = useState(() => selectedAddress !== null);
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
      ? { kind: "loading", address: selectedAddress, includeClosed: false, previous: null }
      : { kind: "idle" },
  );
  const [queueMutationState, setQueueMutationState] = useState<QueueMutationState>({
    kind: "idle",
  });
  const [eventsSyncState, setEventsSyncState] = useState<EventsSyncState>({
    kind: "idle",
  });
  const [observabilityTab, setObservabilityTab] = useState<"events" | "procs">("events");
  const [observabilityExpanded, setObservabilityExpanded] = useState(true);
  const [actionState, setActionState] = useState<ActionSubmissionState>({
    kind: "idle",
  });

  // Action & AR-4C queue composer inputs
  const [composerTab, setComposerTab] = useState<"queue" | "direct">("queue");
  const [queueMode, setQueueMode] = useState<AgentQueueMode>("auto");
  const [queueGuardOption, setQueueGuardOption] = useState<QueueGuardOption>("none");
  const [idempotencyKey, setIdempotencyKey] = useState<string>(() =>
    generateQueueIdempotencyKey(),
  );
  const [textDraft, setTextDraft] = useState("");
  const [policyMode, setPolicyMode] = useState<SendPolicyMode>("only_if_guard");
  const [waitAfterSendMs, setWaitAfterSendMs] = useState<string>("");
  const [chordInput, setChordInput] = useState("");
  const [interruptConfirming, setInterruptConfirming] = useState(false);

  // Queue inspector interactive state
  const [drainConfirmForce, setDrainConfirmForce] = useState(false);
  const [editingItemId, setEditingItemId] = useState<number | null>(null);
  const [editingDraftText, setEditingDraftText] = useState("");
  const [requeueConfirmItemId, setRequeueConfirmItemId] = useState<number | null>(null);
  const [queueNowMs, setQueueNowMs] = useState(() => Date.now());
  const [inspectedItem, setInspectedItem] = useState<{
    address: string;
    loading: boolean;
    item: AgentQueueItem | null;
    error: string | null;
  } | null>(null);

  const policyInitAddressRef = useRef<string | null>(null);
  const eventsCursorRef = useRef<{ address: string | null; key: string | null }>({
    address: selectedAddress,
    key: null,
  });
  const selectedRef = useRef<string | null>(selectedAddress);
  selectedRef.current = selectedAddress;

  // Reset role-scoped state cleanly when switching credentials / viewer mode
  useEffect(() => {
    if (role.kind === "viewer") {
      setOriginFilter((curr) => (curr === "external" ? "all" : curr));
    } else {
      setServerReadOnlyRefused(false);
    }
  }, [role]);

  const queueIncludeClosedRef = useRef(queueIncludeClosed);
  queueIncludeClosedRef.current = queueIncludeClosed;

  // Reset per-terminal transient composer banners/confirmations on address switch
  useEffect(() => {
    setActionState((curr) =>
      curr.kind === "idle" || ("address" in curr && curr.address === selectedAddress)
        ? curr
        : { kind: "idle" },
    );
    setQueueMutationState((curr) =>
      curr.kind === "idle" || ("address" in curr && curr.address === selectedAddress)
        ? curr
        : { kind: "idle" },
    );
    setEventsSyncState((curr) =>
      curr.kind === "idle" || ("address" in curr && curr.address === selectedAddress)
        ? curr
        : { kind: "idle" },
    );
    setInterruptConfirming(false);
    setRequeueConfirmItemId(null);
    setEditingItemId(null);
    setEditingDraftText("");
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
      setSnapshotState((curr) => reduceSnapshot(curr, { type: "selected", address: selectedAddress }));
      setEventsState((curr) => reduceAgentEvents(curr, { type: "selected", address: selectedAddress }));
      setQueueState((curr) =>
        reduceAgentQueue(curr, {
          type: "selected",
          address: selectedAddress,
          includeClosed: queueIncludeClosedRef.current,
        }),
      );
    }
  }, [selectedAddress]);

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

  // Auto-reset two-step confirmations after timeout
  useEffect(() => {
    if (!interruptConfirming) return;
    const timer = window.setTimeout(() => setInterruptConfirming(false), 4_000);
    return () => window.clearTimeout(timer);
  }, [interruptConfirming]);

  useEffect(() => {
    if (requeueConfirmItemId === null) return;
    const timer = window.setTimeout(() => setRequeueConfirmItemId(null), 6_000);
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
        if (cause instanceof DOMException && cause.name === "AbortError") return;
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
    if (discovery.kind === "error" && discovery.previous) return discovery.previous;
    return [];
  }, [discovery]);

  const visibleAgents = useMemo(() => {
    const roleAgents = visibleAgentsForRole(rawAgents, role);
    return roleAgents.filter((agent) => {
      if (originFilter === "spawn_managed" && agent.origin.kind !== "spawn_managed") {
        return false;
      }
      if (originFilter === "external" && agent.origin.kind !== "external") {
        return false;
      }
      return matchesSearch(agent, query);
    });
  }, [rawAgents, role, originFilter, query]);

  // Select first discovered terminal automatically when none is selected
  useEffect(() => {
    if (discovery.kind !== "ready") return;
    if (selectedAddress === null && discovery.agents.length > 0) {
      onSelectAddress(discovery.agents[0].address);
    }
  }, [discovery, selectedAddress, onSelectAddress]);

  const refreshSnapshotOnce = useCallback(
    async (address: string, bypassEtag: boolean, signal: AbortSignal) => {
      const res = await fetchGlobalAgentSnapshot(address, signal, bypassEtag);
      if (signal.aborted || selectedRef.current !== address) return res;
      if (res.ok) {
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
      }
      return res;
    },
    [],
  );

  const refreshEventsOnce = useCallback(
    async (address: string, forceFull: boolean, signal: AbortSignal) => {
      const requestedAfterKey =
        forceFull || eventsCursorRef.current.address !== address
          ? null
          : eventsCursorRef.current.key;
      const res = await fetchGlobalAgentEvents(address, {
        limit: DEFAULT_AGENT_EVENTS_LIMIT,
        afterKey: requestedAfterKey,
        bypassEtag: forceFull,
        signal,
      });
      if (signal.aborted || selectedRef.current !== address) return res;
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
      const res = await fetchGlobalAgentQueue(address, {
        all: includeClosed,
        limit: DEFAULT_QUEUE_LIST_LIMIT,
        bypassEtag,
        signal,
      });
      if (signal.aborted || selectedRef.current !== address) return res;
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

  // Selected terminal snapshot polling (`GET /api/agents/<addr>/snapshot`)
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
        if (cause instanceof DOMException && cause.name === "AbortError") return;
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

  // Incremental observability events & process tree polling (`GET /api/agents/<addr>/events?after_key=`)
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
        if (!controller.signal.aborted) {
          firstPoll = false;
        }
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
    const timer = window.setInterval(() => void tick(), EVENTS_POLL_MS);
    document.addEventListener("visibilitychange", onVisibility);
    return () => {
      cancelled = true;
      controller?.abort();
      window.clearInterval(timer);
      document.removeEventListener("visibilitychange", onVisibility);
    };
  }, [selectedAddress, refreshSeq, refreshEventsOnce]);

  // Persistent queue polling (`GET /api/agents/<addr>/queue`)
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
        await refreshQueueOnce(selectedAddress, queueIncludeClosed, false, controller.signal);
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
    if (snapshotState.kind !== "idle" && snapshotState.address === selectedAddress) {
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
    queueData?.items.some((item) => item.status === "delivering" && item.claimed_at_ms !== null),
  );
  useEffect(() => {
    if (!hasActiveDelivering) return;
    setQueueNowMs(Date.now());
    const timer = window.setInterval(() => setQueueNowMs(Date.now()), 1_000);
    return () => window.clearInterval(timer);
  }, [hasActiveDelivering]);

  const healthMeta = useMemo(
    () => (eventsData ? describeAgentHealth(eventsData.summary.health, locale) : null),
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
        ? activeSnapshot.fidelity.styled_lines.map((rawLine) => parseStyledLine(rawLine))
        : null,
    [activeSnapshot],
  );
  const selectedSummary = useMemo(
    () => rawAgents.find((a) => a.address === selectedAddress) ?? null,
    [rawAgents, selectedAddress],
  );
  const capabilities = useMemo(
    () =>
      evaluateActionCapabilities(
        role,
        serverReadOnlyRefused,
        snapshotState,
        selectedAddress,
      ),
    [role, serverReadOnlyRefused, snapshotState, selectedAddress],
  );

  const actionSubmitting = actionState.kind === "submitting";

  const dispatchAction = useCallback(
    async (targetAddress: string, action: TuiAction): Promise<boolean> => {
      setActionState({ kind: "submitting", address: targetAddress, action });
      const res = await postGlobalAgentAction(targetAddress, action);
      if (selectedRef.current !== targetAddress) return res.ok;

      if (res.ok) {
        setActionState({
          kind: "succeeded",
          address: targetAddress,
          action,
          outcome: res.data,
          completedAtMs: Date.now(),
        });
        const refreshCtrl = new AbortController();
        void refreshSnapshotOnce(targetAddress, true, refreshCtrl.signal).catch(
          () => undefined,
        );
        void refreshEventsOnce(targetAddress, false, refreshCtrl.signal).catch(
          () => undefined,
        );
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

      // Fail-closed 409 guard_mismatch UX: immediately refresh latest snapshot (never retry!)
      if (res.error.kind === "guard_mismatch") {
        const refreshCtrl = new AbortController();
        void refreshSnapshotOnce(targetAddress, true, refreshCtrl.signal).catch(
          () => {
            setActionState((curr) =>
              reduceAction(curr, {
                type: "conflict_snapshot_refresh_failed",
                address: targetAddress,
              }),
            );
          },
        );
      }
      return false;
    },
    [refreshSnapshotOnce, refreshEventsOnce],
  );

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
    const built = buildSendTextAction({
      text: textDraft,
      mode: policyMode,
      waitTimeoutMs,
      capabilities,
    });
    if (!built.ok) {
      setActionState({
        kind: "failed",
        address: selectedAddress,
        message: built.message,
      });
      return;
    }
    const ok = await dispatchAction(selectedAddress, built.action);
    if (ok) {
      setTextDraft("");
    }
  };

  const handleSendQuickChords = async (keys: string[]): Promise<boolean> => {
    if (!selectedAddress || actionSubmitting) return false;
    const built = buildSendKeysAction({
      keys,
      useGuard: true,
      capabilities,
    });
    if (!built.ok) {
      setActionState({
        kind: "failed",
        address: selectedAddress,
        message: built.message,
      });
      return false;
    }
    return dispatchAction(selectedAddress, built.action);
  };

  const handleSendCustomChords = async () => {
    if (!selectedAddress || actionSubmitting) return;
    const parsed = parseKeyChordList(chordInput);
    if (!parsed.ok) {
      setActionState({
        kind: "failed",
        address: selectedAddress,
        message: parsed.message,
      });
      return;
    }
    const ok = await handleSendQuickChords(parsed.keys);
    if (ok) setChordInput("");
  };

  const handleInterrupt = async () => {
    if (!selectedAddress || actionSubmitting || isReadOnly || capabilities.terminalExited) {
      return;
    }
    if (!interruptConfirming) {
      setInterruptConfirming(true);
      return;
    }
    setInterruptConfirming(false);
    await dispatchAction(selectedAddress, {
      action: "interrupt",
      timeout_ms: 5_000,
    });
  };

  const handleWaitSettled = async () => {
    if (!selectedAddress || actionSubmitting || isReadOnly || capabilities.terminalExited) {
      return;
    }
    await dispatchAction(selectedAddress, {
      action: "wait_settled",
      timeout_ms: 5_000,
    });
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
    (
      targetAddress: string,
      op: "dispatch" | "edit" | "cancel" | "reorder" | "promote" | "requeue" | "drain",
      error: import("../../agentRuntime.ts").AgentHttpError,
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
      if (error.kind === "guard_mismatch") {
        const ctrl = new AbortController();
        void refreshSnapshotOnce(targetAddress, true, ctrl.signal).catch(() => undefined);
      }
    },
    [refreshSnapshotOnce],
  );

  const handleQueueDispatch = async () => {
    if (!selectedAddress || queueSubmitting || isReadOnly) return;
    const built = buildQueueDispatchRequest({
      mode: queueMode,
      text: textDraft,
      key: idempotencyKey,
      guardOption: queueGuardOption,
      capabilities,
    });
    if (!built.ok) {
      setQueueMutationState((curr) =>
        reduceQueueMutation(curr, {
          type: "failed",
          address: selectedAddress,
          op: "dispatch",
          error: { kind: "bad_request", message: built.message },
        }),
      );
      return;
    }
    const targetAddress = selectedAddress;
    setQueueMutationState((curr) =>
      reduceQueueMutation(curr, { type: "started", address: targetAddress, op: "dispatch" }),
    );
    const res = await postGlobalAgentQueueDispatch(targetAddress, built.request);
    if (selectedRef.current !== targetAddress) return;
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
      setTextDraft("");
      setIdempotencyKey(generateQueueIdempotencyKey());
      refreshAfterQueueMutation(targetAddress, true);
    } else {
      handleQueueMutationFailure(targetAddress, "dispatch", res.error);
    }
  };

  const handleQueueDrain = async () => {
    if (!selectedAddress || queueSubmitting || isReadOnly || capabilities.terminalExited) return;
    const targetAddress = selectedAddress;
    const req: import("../../agentRuntime.ts").AgentQueueDrainRequest = {};
    if (drainConfirmForce) {
      req.force = true;
    } else if (queueGuardOption === "expected_guard" && capabilities.guarded.allowed) {
      req.expected_guard = capabilities.guarded.guard;
    }
    setQueueMutationState((curr) =>
      reduceQueueMutation(curr, { type: "started", address: targetAddress, op: "drain" }),
    );
    const res = await postGlobalAgentQueueDrain(targetAddress, req);
    if (selectedRef.current !== targetAddress) return;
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
    setQueueMutationState((curr) =>
      reduceQueueMutation(curr, { type: "started", address: targetAddress, op: "edit" }),
    );
    const res = await patchGlobalAgentQueueItem(targetAddress, id, editingDraftText);
    if (selectedRef.current !== targetAddress) return;
    if (res.ok) {
      setEditingItemId(null);
      setEditingDraftText("");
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
      reduceQueueMutation(curr, { type: "started", address: targetAddress, op: "cancel" }),
    );
    const res = await deleteGlobalAgentQueueItem(targetAddress, id);
    if (selectedRef.current !== targetAddress) return;
    if (res.ok) {
      if (editingItemId === id) {
        setEditingItemId(null);
        setEditingDraftText("");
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
          message: tr(locale, `已取消队列项 #${id}`, `Cancelled queue item #${id}`),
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
    direction: import("../../agentRuntime.ts").ReorderDirection,
  ) => {
    if (!selectedAddress || queueSubmitting || isReadOnly || !queueData) return;
    const target = computeReorderTargetBeforeId(queueData.items, id, direction);
    if (!target.ok) return;
    const targetAddress = selectedAddress;
    setQueueMutationState((curr) =>
      reduceQueueMutation(curr, { type: "started", address: targetAddress, op: "reorder" }),
    );
    const res = await postGlobalAgentQueueReorder(targetAddress, id, target.beforeId);
    if (selectedRef.current !== targetAddress) return;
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
    if (!selectedAddress || queueSubmitting || isReadOnly || capabilities.terminalExited) return;
    const targetAddress = selectedAddress;
    const req: import("../../agentRuntime.ts").AgentQueuePromoteRequest = {};
    if (queueGuardOption === "force") {
      req.force = true;
    } else if (queueGuardOption === "expected_guard" && capabilities.guarded.allowed) {
      req.expected_guard = capabilities.guarded.guard;
    }
    setQueueMutationState((curr) =>
      reduceQueueMutation(curr, { type: "started", address: targetAddress, op: "promote" }),
    );
    const res = await postGlobalAgentQueuePromote(targetAddress, id, req);
    if (selectedRef.current !== targetAddress) return;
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
            ? tr(locale, `已置顶并立即投递 #${id}`, `Promoted and dispatched #${id}`)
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
      reduceQueueMutation(curr, { type: "started", address: targetAddress, op: "requeue" }),
    );
    const res = await postGlobalAgentQueueRequeue(targetAddress, id);
    if (selectedRef.current !== targetAddress) return;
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
    setInspectedItem({ address: targetAddress, loading: true, item: null, error: null });
    const res = await fetchGlobalAgentQueueItem(targetAddress, id, { bypassEtag: true });
    if (selectedRef.current !== targetAddress) return;
    if (res.ok) {
      setInspectedItem({ address: targetAddress, loading: false, item: res.data, error: null });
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
    const res = await postGlobalAgentEventsSync(targetAddress, {});
    if (selectedRef.current !== targetAddress) return;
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
      void refreshEventsOnce(targetAddress, false, ctrl.signal).catch(() => undefined);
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
            <SquareTerminal size={16} className="shrink-0 text-muted-foreground" />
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
                {role.kind === "viewer" ? ` (${relativeTime(role.expiresAtMs)})` : ""}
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
          className={cx(
            chip(includeAll),
            "pointer-coarse:h-10",
            FOCUS_RING,
          )}
          title={
            isReadOnly
              ? "切换 GET /api/agents?all=true（包含已退出的 Spawn 托管终端）"
              : "切换 GET /api/agents?all=true（包含已退出终端；外部终端可见性由角色权限控制）"
          }
        >
          {includeAll ? tr(locale, "包含已退出 (?all=true)", "Include exited (?all=true)") : tr(locale, "仅运行中", "Live only")}
        </button>
        <Button
          onClick={() => setRefreshSeq((s) => s + 1)}
          className="pointer-coarse:h-10"
          title={tr(locale, "立即刷新全局终端列表与当前屏幕快照", "Refresh agents list and terminal snapshot")}
        >
          <RefreshCw size={13} />
          {tr(locale, "刷新", "Refresh")}
        </Button>
      </PageHeader>

      <div className="flex min-h-0 min-w-0 flex-1 flex-col md:flex-row">
        {/* Left pane: Global Herdr Terminal Discovery */}
        <section
          aria-label="Global Herdr terminals"
          className={cx(
            "min-h-0 flex-col border-surface-border bg-app-shell md:w-72 md:shrink-0 md:border-r lg:w-80",
            showListOnMobile ? "flex flex-1 md:flex-none" : "hidden md:flex",
          )}
        >
          <div className="shrink-0 space-y-2 border-b border-surface-border p-3">
            <div className="relative">
              <Search
                size={13}
                aria-hidden="true"
                className="pointer-events-none absolute top-1/2 left-2.5 -translate-y-1/2 text-faint-foreground"
              />
              <input
                type="search"
                value={query}
                onChange={(e) => setQuery(e.target.value)}
                placeholder="筛选地址、名称、工作目录或引擎…"
                aria-label="筛选发现的全局终端"
                className={cx(
                  "h-9 w-full rounded-control border border-surface-border bg-surface pr-2.5 pl-8 text-label text-foreground placeholder:text-faint-foreground pointer-coarse:h-11",
                  FOCUS_RING_INSET,
                )}
              />
            </div>

            <div className="flex flex-wrap items-center gap-1.5">
              <button
                type="button"
                onClick={() => setOriginFilter("all")}
                className={cx(chip(originFilter === "all"), "pointer-coarse:h-10", FOCUS_RING)}
              >
                全部 ({visibleAgentsForRole(rawAgents, role).length})
              </button>
              <button
                type="button"
                onClick={() => setOriginFilter("spawn_managed")}
                className={cx(
                  chip(originFilter === "spawn_managed"),
                  "pointer-coarse:h-10",
                  FOCUS_RING,
                )}
              >
                Spawn 受管
              </button>
              {role.kind !== "viewer" && (
                <button
                  type="button"
                  onClick={() => setOriginFilter("external")}
                  className={cx(
                    chip(originFilter === "external"),
                    "pointer-coarse:h-10",
                    FOCUS_RING,
                  )}
                >
                  外部终端
                </button>
              )}
            </div>
          </div>

          <div className="min-h-0 flex-1 overflow-y-auto p-2">
            {discovery.kind === "loading" && rawAgents.length === 0 ? (
              <div className="grid h-40 place-items-center text-caption text-faint-foreground">
                正在发现全局 Herdr 终端…
              </div>
            ) : discovery.kind === "unauthorized" ? (
              <div className="rounded-control bg-fail-tint p-3 text-caption text-destructive">
                {discovery.message}
              </div>
            ) : discovery.kind === "forbidden" ? (
              <div className="rounded-control bg-fail-tint p-3 text-caption text-destructive">
                {discovery.message}
              </div>
            ) : (
              <>
                {discovery.kind === "error" && (
                  <div className="mb-2 rounded-control bg-fail-tint px-3 py-2 text-caption text-destructive">
                    {discovery.message}
                  </div>
                )}
                {visibleAgents.length === 0 ? (
                  <EmptyState
                    icon={<SquareTerminal size={18} />}
                    title="未发现匹配的终端"
                    hint={
                      isReadOnly
                        ? includeAll
                          ? "当前无运行中或已退出的 Spawn 受管 Herdr 终端（ReadOnlyViewer 不会显示外部非受管终端）。"
                          : "当前无运行中的 Spawn 受管 Herdr 终端；可切换「包含已退出 (?all=true)」查看历史 Spawn 终端（外部终端仍不曝光）。"
                        : "确认 herdr-core 正在运行，或切换「仅运行中 / 包含已退出 (?all=true)」查看更多终端。"
                    }
                    className="px-3 py-10"
                  />
                ) : (
                  <ul className="space-y-1">
                    {visibleAgents.map((terminal) => {
                      const selected = terminal.address === selectedAddress;
                      const stBadge = agentStatusBadge(terminal.agent_status);
                      const liveMeta = liveStateLabel(terminal.state);
                      return (
                        <li key={terminal.address}>
                          <button
                            type="button"
                            onClick={() => {
                              onSelectAddress(terminal.address);
                              setMobileDetailOpen(true);
                            }}
                            aria-current={selected ? "true" : undefined}
                            className={cx(
                              "flex min-h-11 w-full flex-col gap-1 rounded-control px-2.5 py-2 text-left transition-colors",
                              FOCUS_RING_INSET,
                              selected
                                ? "bg-surface-selected shadow-hairline"
                                : "hover:bg-surface-hover",
                            )}
                          >
                            <div className="flex min-w-0 items-center gap-1.5">
                              <span className="truncate font-mono text-label font-semibold text-foreground">
                                {terminal.address}
                              </span>
                              {terminal.origin.kind === "spawn_managed" ? (
                                <Badge tone="purple">Spawn</Badge>
                              ) : (
                                <Badge tone="neutral">External</Badge>
                              )}
                              <Badge
                                tone={stBadge.tone}
                                dot
                                live={terminal.agent_status === "working"}
                                className="ml-auto"
                              >
                                {stBadge.label}
                              </Badge>
                            </div>
                            <div className="flex min-w-0 items-center gap-1.5 text-caption text-muted-foreground">
                              <span className="min-w-0 flex-1 truncate">
                                {terminal.name ?? (terminal.title || terminal.argv[0] || "terminal")}
                              </span>
                              <span className="tnum shrink-0 font-mono text-micro text-faint-foreground">
                                {terminal.cols}×{terminal.rows} · T{terminal.turn}
                              </span>
                            </div>
                            <div className="flex min-w-0 items-center gap-1.5 text-micro text-faint-foreground">
                              <Badge tone={liveMeta.tone}>{liveMeta.label}</Badge>
                              {terminal.agent && (
                                <span className="shrink-0 font-mono text-muted-foreground">
                                  {terminal.agent}
                                </span>
                              )}
                              <span className="min-w-0 flex-1 truncate font-mono">
                                {terminal.cwd}
                              </span>
                            </div>
                            {terminal.telemetry && (
                              <div className="flex min-w-0 items-center gap-1.5 font-mono text-micro text-faint-foreground">
                                <span className="tnum shrink-0">
                                  {formatRssKib(terminal.telemetry.total_rss_kib)}
                                </span>
                                {terminal.telemetry.child_count > 0 && (
                                  <Badge tone="neutral">+{terminal.telemetry.child_count}</Badge>
                                )}
                                {terminal.session ? (
                                  <Badge tone="purple">
                                    {terminal.session.format.replace(/_(rollout_)?jsonl$/, "")}
                                  </Badge>
                                ) : terminal.telemetry.discovery_status.status === "read_failed" ? (
                                  <Badge tone="warning">
                                    {tr(locale, "会话读取失败", "read_failed")}
                                  </Badge>
                                ) : null}
                                {terminal.telemetry.active_command && (
                                  <span className="min-w-0 flex-1 truncate">
                                    {terminal.telemetry.active_command}
                                  </span>
                                )}
                              </div>
                            )}
                          </button>
                        </li>
                      );
                    })}
                  </ul>
                )}
              </>
            )}
          </div>
        </section>

        {/* Right pane: Live Snapshot & Guarded TUI Control */}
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
                <ShieldAlert size={18} className="mt-0.5 shrink-0 text-destructive" />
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
              {/* Snapshot Metadata Card */}
              <Card>
                <CardHeader
                  icon={<SquareTerminal size={14} />}
                  title={
                    <span className="flex flex-wrap items-center gap-2">
                      <span className="font-mono font-semibold">
                        {selectedAddress}
                      </span>
                      {selectedSummary?.origin.kind === "spawn_managed" ? (
                        <Badge tone="purple">
                          Spawn · {selectedSummary.origin.terminal_name}
                        </Badge>
                      ) : selectedSummary?.origin.kind === "external" ? (
                        <Badge tone="neutral">External</Badge>
                      ) : null}
                      {activeSnapshot && (
                        <>
                          <Badge
                            tone={agentStatusBadge(activeSnapshot.agent_status).tone}
                            dot
                            live={activeSnapshot.agent_status === "working"}
                          >
                            {agentStatusBadge(activeSnapshot.agent_status).label}
                          </Badge>
                          <Badge
                            tone={liveStateLabel(activeSnapshot.live_state).tone}
                          >
                            {liveStateLabel(activeSnapshot.live_state).label}
                          </Badge>
                        </>
                      )}
                    </span>
                  }
                  meta={
                    activeSnapshot ? (
                      <span className="tnum flex flex-wrap items-center gap-2 font-mono text-micro">
                        <span>
                          {activeSnapshot.cols}×{activeSnapshot.rows}
                        </span>
                        {selectedSummary && <span>T{selectedSummary.turn}</span>}
                        <span
                          className="rounded bg-inset px-1.5 py-px text-foreground select-all"
                          title={`Endpoint: ${agentSnapshotUrl(selectedAddress)} | guard=${activeSnapshot.guard}`}
                        >
                          guard {activeSnapshot.guard}
                        </span>
                      </span>
                    ) : (
                      <span>加载中…</span>
                    )
                  }
                />

                {activeSnapshot && (
                  <div className="flex flex-wrap items-center gap-2 px-4 py-2.5 text-caption">
                    {activeSnapshot.fidelity.fidelity === "styled_vt" ? (
                      <>
                        <Badge tone="success" size="md" dot>
                          StyledVt
                        </Badge>
                        <span className="font-mono text-muted-foreground">
                          cursor{" "}
                          {activeSnapshot.fidelity.cursor
                            ? `(${activeSnapshot.fidelity.cursor.row}, ${activeSnapshot.fidelity.cursor.col})`
                            : "—"}
                        </span>
                        <span className="text-faint-foreground">·</span>
                        <span className="font-mono text-muted-foreground">
                          alt-screen:{" "}
                          {activeSnapshot.fidelity.alt_screen ? "on" : "off"}
                        </span>
                        <span className="text-faint-foreground">·</span>
                        <span className="text-success">选区可观测</span>
                      </>
                    ) : (
                      <>
                        <Badge tone="warning" size="md" dot>
                          PlainTextOnly
                        </Badge>
                        <span className="font-mono text-muted-foreground">
                          read_mode={readModeText(activeSnapshot.fidelity)}
                        </span>
                        <span className="text-faint-foreground">·</span>
                        <span className="text-muted-foreground">
                          {activeSnapshot.fidelity.complete ? "complete=true" : "truncated"}
                        </span>
                        {activeSnapshot.fidelity.why && (
                          <>
                            <span className="text-faint-foreground">·</span>
                            <span className="font-mono text-warning">
                              why={activeSnapshot.fidelity.why}
                            </span>
                          </>
                        )}
                      </>
                    )}

                    {activeSnapshot.agent && (
                      <Badge tone="neutral">{activeSnapshot.agent}</Badge>
                    )}
                    {activeSnapshot.rule && (
                      <Badge tone="info">rule: {activeSnapshot.rule}</Badge>
                    )}
                    {activeSnapshot.blocker_visible && (
                      <Badge tone="warning" icon={<AlertTriangle size={11} />}>
                        blocker_visible
                      </Badge>
                    )}
                    {activeSnapshot.title && (
                      <span className="ml-auto max-w-full truncate text-micro text-faint-foreground">
                        {activeSnapshot.title}
                      </span>
                    )}
                  </div>
                )}

                {scopedSnapshotState.kind === "error" && (
                  <div className="border-t border-surface-border bg-fail-tint px-4 py-2 text-caption text-destructive">
                    {scopedSnapshotState.message}
                  </div>
                )}

                {(eventsData || selectedSummary?.telemetry || eventsState.kind === "error") && (
                  <div className="space-y-1.5 border-t border-surface-border bg-inset/60 px-4 py-2.5 text-caption">
                    <div className="flex flex-wrap items-center gap-2">
                      {healthMeta && (
                        <Badge
                          tone={healthMeta.tone}
                          size="md"
                          dot
                          live={healthMeta.live}
                          title={healthMeta.detail ?? undefined}
                        >
                          {healthMeta.label}
                          {healthMeta.detail ? ` · ${healthMeta.detail}` : ""}
                        </Badge>
                      )}
                      {discoveryStatusMeta && (
                        <Badge
                          tone={discoveryStatusMeta.tone}
                          title={discoveryStatusMeta.detail ?? undefined}
                        >
                          {discoveryStatusMeta.label}
                          {eventsData?.session
                            ? ` (${eventsData.session.format.replace(/_(rollout_)?jsonl$/, "")})`
                            : discoveryStatusMeta.detail
                              ? ` (${discoveryStatusMeta.detail})`
                              : ""}
                        </Badge>
                      )}
                      {selectedRssKib !== null && (
                        <span className="inline-flex items-center gap-1 font-mono text-micro text-muted-foreground">
                          <Cpu size={11} className="text-faint-foreground" />
                          VmRSS {formatRssKib(selectedRssKib)}
                          {selectedChildCount !== null && (
                            <span>
                              · {tr(locale, "子进程", "children")} {selectedChildCount}
                              {selectedProcessCount !== null ? `/${selectedProcessCount}` : ""}
                            </span>
                          )}
                        </span>
                      )}
                      {eventsData && (
                        <span className="ml-auto tnum font-mono text-micro text-muted-foreground">
                          {eventsData.summary.usage_totals.last_model
                            ? `${eventsData.summary.usage_totals.last_model} · `
                            : ""}
                          T{eventsData.summary.turn_count} · tools {eventsData.summary.tool_call_count}
                          {eventsData.summary.tool_error_count > 0 && (
                            <span className="text-destructive">
                              {" "}
                              ({eventsData.summary.tool_error_count} err)
                            </span>
                          )}
                          {" · "}
                          {formatTokenCount(eventsData.summary.usage_totals.input_tokens)}/
                          {formatTokenCount(eventsData.summary.usage_totals.output_tokens)} tok
                          {eventsData.summary.usage_totals.cache_read_tokens > 0
                            ? ` (${formatTokenCount(eventsData.summary.usage_totals.cache_read_tokens)} cached)`
                            : ""}
                        </span>
                      )}
                    </div>

                    {(selectedLeafCommand || (eventsData && eventsData.summary.in_flight_tools.length > 0)) && (
                      <div className="flex flex-wrap items-center gap-1.5">
                        {eventsData?.summary.in_flight_tools.map((tool, idx) => (
                          <Badge
                            key={tool.tool_call_id ?? `${tool.tool_name}-${idx}`}
                            tone="info"
                            dot
                            live
                            icon={<Wrench size={10} />}
                            title={tool.summary}
                          >
                            {tool.tool_name}
                            {tool.summary ? `: ${tool.summary.slice(0, 48)}` : ""}
                          </Badge>
                        ))}
                        {selectedLeafCommand && (
                          <span className="max-w-full truncate rounded bg-surface px-2 py-0.5 font-mono text-micro text-muted-foreground shadow-hairline">
                            {tr(locale, "叶进程", "leaf")}: {selectedLeafCommand}
                          </span>
                        )}
                      </div>
                    )}

                    {eventsData?.summary.last_error && (
                      <div className="truncate font-mono text-micro text-destructive">
                        {tr(locale, "最近错误", "Last error")}: {eventsData.summary.last_error}
                      </div>
                    )}
                    {eventsState.kind === "error" && (
                      <div className="truncate font-mono text-micro text-warning">
                        {tr(locale, "事件流轮询提示", "Events stream notice")}: {eventsState.message}
                      </div>
                    )}
                  </div>
                )}
              </Card>

              {/* Terminal Screen Viewport (`data-theme="dark"` required alongside `bg-terminal` per contrast.mjs) */}
              <section
                data-theme="dark"
                aria-label="Live terminal screen snapshot"
                className="flex min-h-[200px] flex-1 flex-col overflow-hidden rounded-card border border-surface-border bg-terminal shadow-card"
              >
                <header className="flex min-h-9 shrink-0 flex-wrap items-center gap-2 border-b border-white/[0.08] px-3.5 py-1.5 text-caption">
                  <span className="font-mono font-medium text-foreground">
                    Screen Capture
                  </span>
                  {activeSnapshot && (
                    <span className="font-mono text-micro text-muted-foreground">
                      {activeSnapshot.fidelity.fidelity === "styled_vt"
                        ? `${activeSnapshot.fidelity.styled_lines.length} styled lines`
                        : `${activeSnapshot.plain_lines.length} plain lines`}
                    </span>
                  )}
                  {scopedSnapshotState.kind === "ready" && (
                    <span className="ml-auto inline-flex items-center gap-1 font-mono text-micro text-faint-foreground">
                      <Clock size={11} />
                      {relativeTime(scopedSnapshotState.capturedAtMs)}
                    </span>
                  )}
                </header>

                <div className="min-h-0 flex-1 overflow-auto px-3.5 py-3 font-mono text-[12px] leading-5 text-terminal-foreground">
                  {activeSnapshot === null ? (
                    <div className="grid h-36 place-items-center text-caption text-faint-foreground">
                      正在获取屏幕快照…
                    </div>
                  ) : parsedStyledLines !== null ? (
                    <pre className="whitespace-pre-wrap break-words font-[inherit]">
                      {parsedStyledLines.length === 0 ? (
                        <span className="text-faint-foreground">(empty screen)</span>
                      ) : (
                        parsedStyledLines.map((spans, lineIdx) => (
                          <div key={lineIdx} className="min-h-5">
                            {spans.length === 0
                              ? " "
                              : spans.map((span, spanIdx) => (
                                  <span
                                    key={spanIdx}
                                    className={spanClassName(span)}
                                  >
                                    {span.text}
                                  </span>
                                ))}
                          </div>
                        ))
                      )}
                    </pre>
                  ) : (
                    <pre className="whitespace-pre-wrap break-words font-[inherit]">
                      {activeSnapshot.plain_lines.length === 0
                        ? " "
                        : activeSnapshot.plain_lines.map((line, lineIdx) => (
                            <div key={lineIdx} className="min-h-5">
                              {line || " "}
                            </div>
                          ))}
                    </pre>
                  )}
                </div>

                {activeSnapshot && activeSnapshot.choices.length > 0 && (
                  <div className="shrink-0 border-t border-white/[0.08] bg-white/[0.03] px-3.5 py-2">
                    <div className="mb-1 text-micro font-medium text-muted-foreground">
                      检测到的交互选项（choices）
                    </div>
                    <div className="flex flex-wrap gap-1.5">
                      {activeSnapshot.choices.map((choice) => (
                        <span
                          key={`${choice.line_index}:${choice.label}`}
                          className={cx(
                            "inline-flex items-center gap-1.5 rounded border px-2 py-0.5 font-mono text-micro",
                            choice.selected
                              ? "border-info bg-info-tint font-semibold text-info"
                              : "border-white/15 text-muted-foreground",
                          )}
                        >
                          {choice.selected && <span>❯</span>}
                          {choice.index !== null && <span>[{choice.index}]</span>}
                          <span>{choice.label}</span>
                        </span>
                      ))}
                    </div>
                  </div>
                )}
              </section>

              {/* Fail-Closed Banners: PlainTextOnly / Conflict / 403 / Result */}
              {!isReadOnly &&
                activeSnapshot &&
                activeSnapshot.fidelity.fidelity === "plain_text_only" && (
                  <div
                    role="status"
                    className="flex items-start gap-2.5 rounded-card border border-warning/30 bg-wait-tint px-3.5 py-2.5 text-caption text-warning"
                  >
                    <AlertTriangle size={15} className="mt-0.5 shrink-0" />
                    <div className="space-y-0.5">
                      <div className="font-semibold">
                        PlainTextOnly 降级模式：已禁用依赖选区校验的 guarded 动作
                      </div>
                      <p>
                        {capabilities.guarded.allowed ? "" : capabilities.guarded.message}
                      </p>
                    </div>
                  </div>
                )}

              {visibleActionState.kind === "conflict_guard_mismatch" && (
                <div
                  role="alert"
                  className="flex items-start gap-2.5 rounded-card border border-warning/40 bg-wait-tint px-3.5 py-3 text-caption text-warning"
                >
                  <AlertTriangle size={16} className="mt-0.5 shrink-0" />
                  <div className="min-w-0 flex-1 space-y-1">
                    <div className="font-semibold">
                      ScreenGuard 冲突（HTTP 409 guard_mismatch）— 已停止自动提交
                    </div>
                    <p className="break-words">{visibleActionState.message}</p>
                    <div className="flex flex-wrap gap-3 font-mono text-micro">
                      <span>期望旧 Guard: {visibleActionState.staleGuard ?? "—"}</span>
                      <span>
                        {visibleActionState.refreshPhase === "refreshing"
                          ? "正在自动刷新最新快照…"
                          : visibleActionState.refreshPhase === "refreshed"
                            ? `已自动刷新最新 Guard: ${visibleActionState.freshGuard ?? "—"}（请确认屏幕后手动重发）`
                            : "快照自动刷新失败，请点击右上角「刷新」后重发"}
                      </span>
                    </div>
                  </div>
                  <button
                    type="button"
                    onClick={() => setActionState({ kind: "idle" })}
                    className="shrink-0 rounded px-2 py-1 text-micro font-medium underline hover:opacity-80"
                  >
                    已知悉
                  </button>
                </div>
              )}

              {visibleActionState.kind === "blocked_unobservable_selection" && (
                <div
                  role="alert"
                  className="rounded-card bg-wait-tint px-3.5 py-2.5 text-caption text-warning"
                >
                  {visibleActionState.message}
                </div>
              )}

              {visibleActionState.kind === "forbidden_readonly" && (
                <div
                  role="alert"
                  className="flex items-start gap-2 rounded-card bg-fail-tint px-3.5 py-2.5 text-caption text-destructive"
                >
                  <ShieldAlert size={15} className="mt-0.5 shrink-0" />
                  <div>{visibleActionState.message}</div>
                </div>
              )}

              {visibleActionState.kind === "failed" && (
                <div
                  role="alert"
                  className="rounded-card bg-fail-tint px-3.5 py-2.5 text-caption text-destructive"
                >
                  {visibleActionState.message}
                </div>
              )}

              {visibleActionState.kind === "succeeded" && (
                <div
                  role="status"
                  className="flex items-center gap-2 rounded-card bg-ok-tint px-3.5 py-2.5 text-caption text-success"
                >
                  <CheckCircle2 size={15} className="shrink-0" />
                  <span>{formatActionOutcome(visibleActionState.outcome)}</span>
                </div>
              )}

              {/* AR-4C Queue Mutation Banners (409 conflicts, 403, errors, success) */}
              {visibleQueueMutationState.kind === "conflict_idempotency" && (
                <div
                  role="alert"
                  className="flex flex-wrap items-start gap-2.5 rounded-card border border-warning/40 bg-wait-tint px-3.5 py-3 text-caption text-warning"
                >
                  <AlertTriangle size={16} className="mt-0.5 shrink-0" />
                  <div className="min-w-0 flex-1 space-y-1">
                    <div className="font-semibold">
                      {tr(
                        locale,
                        "幂等键冲突（HTTP 409 idempotency_conflict）",
                        "Idempotency key conflict (HTTP 409)",
                      )}
                    </div>
                    <p className="break-words">{visibleQueueMutationState.message}</p>
                    <p className="font-mono text-micro">key={idempotencyKey}</p>
                  </div>
                  <div className="flex shrink-0 items-center gap-2">
                    <button
                      type="button"
                      onClick={() => {
                        setIdempotencyKey(generateQueueIdempotencyKey());
                        setQueueMutationState({ kind: "idle" });
                      }}
                      className={cx(
                        "rounded-control border border-warning/40 bg-surface px-2.5 py-1 text-micro font-medium text-foreground hover:bg-surface-hover",
                        FOCUS_RING,
                      )}
                    >
                      {tr(locale, "生成新 Key", "New key")}
                    </button>
                    <button
                      type="button"
                      onClick={() => setQueueMutationState({ kind: "idle" })}
                      className="rounded px-2 py-1 text-micro font-medium underline hover:opacity-80"
                    >
                      {tr(locale, "关闭", "Dismiss")}
                    </button>
                  </div>
                </div>
              )}

              {visibleQueueMutationState.kind === "conflict_guard_mismatch" && (
                <div
                  role="alert"
                  className="flex flex-wrap items-start gap-2.5 rounded-card border border-warning/40 bg-wait-tint px-3.5 py-3 text-caption text-warning"
                >
                  <AlertTriangle size={16} className="mt-0.5 shrink-0" />
                  <div className="min-w-0 flex-1 space-y-1">
                    <div className="font-semibold">
                      {tr(
                        locale,
                        "队列投递 ScreenGuard / 保真度冲突（HTTP 409）— 已停止自动提交",
                        "Queue delivery ScreenGuard / fidelity conflict (HTTP 409) — stopped",
                      )}
                    </div>
                    <p className="break-words">{visibleQueueMutationState.message}</p>
                    <div className="flex flex-wrap gap-3 font-mono text-micro">
                      <span>
                        {tr(locale, "期望 Guard", "Expected")}:{" "}
                        {visibleQueueMutationState.expectedGuard ?? "—"}
                      </span>
                      <span>
                        {tr(locale, "服务端 Guard", "Server")}:{" "}
                        {visibleQueueMutationState.actualGuard ?? "—"}
                      </span>
                      <span>
                        {tr(locale, "最新快照 Guard", "Latest snapshot")}:{" "}
                        {activeSnapshot?.guard ?? "—"}
                      </span>
                    </div>
                  </div>
                  <button
                    type="button"
                    onClick={() => setQueueMutationState({ kind: "idle" })}
                    className="shrink-0 rounded px-2 py-1 text-micro font-medium underline hover:opacity-80"
                  >
                    {tr(locale, "已知悉", "Dismiss")}
                  </button>
                </div>
              )}

              {visibleQueueMutationState.kind === "conflict_state" && (
                <div
                  role="alert"
                  className="flex items-start justify-between gap-2 rounded-card border border-warning/40 bg-wait-tint px-3.5 py-2.5 text-caption text-warning"
                >
                  <span className="break-words">{visibleQueueMutationState.message}</span>
                  <button
                    type="button"
                    onClick={() => setQueueMutationState({ kind: "idle" })}
                    className="shrink-0 text-micro underline hover:opacity-80"
                  >
                    {tr(locale, "关闭", "Dismiss")}
                  </button>
                </div>
              )}

              {(visibleQueueMutationState.kind === "forbidden_readonly" ||
                visibleQueueMutationState.kind === "unauthorized" ||
                visibleQueueMutationState.kind === "failed") && (
                <div
                  role="alert"
                  className="flex items-start justify-between gap-2 rounded-card bg-fail-tint px-3.5 py-2.5 text-caption text-destructive"
                >
                  <span className="break-words">{visibleQueueMutationState.message}</span>
                  <button
                    type="button"
                    onClick={() => setQueueMutationState({ kind: "idle" })}
                    className="shrink-0 text-micro underline hover:opacity-80"
                  >
                    {tr(locale, "关闭", "Dismiss")}
                  </button>
                </div>
              )}

              {visibleQueueMutationState.kind === "succeeded" && (
                <div
                  role="status"
                  className="flex items-center justify-between gap-2 rounded-card bg-ok-tint px-3.5 py-2.5 text-caption text-success"
                >
                  <div className="flex min-w-0 items-center gap-2">
                    <CheckCircle2 size={15} className="shrink-0" />
                    <span className="truncate">{visibleQueueMutationState.message}</span>
                  </div>
                  <button
                    type="button"
                    onClick={() => setQueueMutationState({ kind: "idle" })}
                    className="shrink-0 text-micro underline hover:opacity-80"
                  >
                    {tr(locale, "关闭", "Dismiss")}
                  </button>
                </div>
              )}

              {/* RBAC-Gated Control Panel */}
              {isReadOnly ? (
                <Card className="p-3.5">
                  <div className="flex items-center gap-2 text-caption text-muted-foreground">
                    <Lock size={14} className="shrink-0 text-info" />
                    <span>
                      {capabilities.readOnlyReason ??
                        tr(
                          locale,
                          "只读权限受限：变更操作控件（队列派发 / 编辑 / 重排 / 置顶 / 重入队 / 排空 / SendText / SendKeys / Interrupt / Ledger Sync）已隐藏并禁用。",
                          "Read-only access: mutation controls (Queue dispatch/edit/reorder/promote/requeue/drain, Direct TUI actions, and Ledger Sync) are hidden and disabled.",
                        )}
                    </span>
                  </div>
                </Card>
              ) : (
                <Card className="space-y-3 p-3.5">
                  <div className="flex flex-wrap items-center justify-between gap-2 border-b border-surface-border pb-2.5">
                    <div className="flex flex-wrap items-center gap-1.5" role="tablist" aria-label={tr(locale, "指令投递方式", "Dispatch Composer Mode")}>
                      <button
                        type="button"
                        role="tab"
                        aria-selected={composerTab === "queue"}
                        onClick={() => setComposerTab("queue")}
                        className={cx(chip(composerTab === "queue"), FOCUS_RING)}
                      >
                        <ListOrdered size={12} />
                        {tr(locale, "持久队列派发 (AR-4C)", "Persistent Queue (AR-4C)")}
                      </button>
                      <button
                        type="button"
                        role="tab"
                        aria-selected={composerTab === "direct"}
                        onClick={() => setComposerTab("direct")}
                        className={cx(chip(composerTab === "direct"), FOCUS_RING)}
                      >
                        <Send size={12} />
                        {tr(locale, "直连 TUI 控制", "Direct TUI")}
                      </button>
                    </div>
                    <span className="font-mono text-micro text-faint-foreground">
                      {composerTab === "queue"
                        ? "POST /api/agents/<addr>/queue"
                        : "POST /api/agents/<addr>/action"}
                    </span>
                  </div>

                  {composerTab === "queue" ? (
                    <div className="space-y-2.5">
                      {/* Delivery Mode Pills */}
                      <div className="flex flex-wrap items-center justify-between gap-2">
                        <span className="text-caption font-medium text-foreground">
                          {tr(locale, "投递模式 (mode)", "Delivery Mode")}
                        </span>
                        <span className="text-micro text-faint-foreground">
                          {describeQueueMode(queueMode, locale).hint}
                        </span>
                      </div>

                      <div
                        className="flex flex-wrap gap-1.5"
                        role="radiogroup"
                        aria-label={tr(locale, "队列投递模式", "Queue Delivery Mode")}
                      >
                        {QUEUE_MODES.map((mode) => {
                          const meta = describeQueueMode(mode, locale);
                          const active = queueMode === mode;
                          const exitedDisabled = capabilities.terminalExited && mode !== "queue";
                          return (
                            <button
                              key={mode}
                              type="button"
                              role="radio"
                              aria-checked={active}
                              disabled={exitedDisabled}
                              onClick={() => {
                                setQueueMode(mode);
                                if (mode === "queue") {
                                  setQueueGuardOption("none");
                                }
                              }}
                              title={
                                exitedDisabled
                                  ? tr(
                                      locale,
                                      "终端已退出，仅允许 queue 模式持久化追加",
                                      "Terminal exited: only persistent 'queue' mode is allowed",
                                    )
                                  : meta.hint
                              }
                              className={cx(
                                "inline-flex h-8 items-center gap-1.5 rounded-control px-2.5 text-caption transition-colors pointer-coarse:h-11",
                                FOCUS_RING,
                                exitedDisabled
                                  ? "cursor-not-allowed bg-inset text-faint-foreground opacity-55"
                                  : active
                                    ? "bg-surface-selected font-semibold text-foreground shadow-hairline"
                                    : "bg-inset text-muted-foreground hover:bg-surface-hover hover:text-foreground",
                              )}
                            >
                              <span className="font-mono">{meta.label}</span>
                            </button>
                          );
                        })}
                      </div>

                      {/* Delivery Guard & Idempotency Key */}
                      <div className="flex flex-wrap items-center justify-between gap-2 pt-0.5">
                        <div className="flex flex-wrap items-center gap-1.5" role="radiogroup" aria-label={tr(locale, "屏幕守卫选项", "Delivery Guard Option")}>
                          {(
                            [
                              { opt: "none", label: tr(locale, "无 Guard", "No guard") },
                              { opt: "expected_guard", label: tr(locale, "绑定 ScreenGuard", "Expected Guard") },
                              { opt: "force", label: tr(locale, "强制 (force=true)", "Force (force=true)") },
                            ] as const
                          ).map(({ opt, label }) => {
                            const disabled =
                              queueMode === "queue" ||
                              (opt === "expected_guard" && !capabilities.guarded.allowed);
                            const active = queueGuardOption === opt;
                            return (
                              <button
                                key={opt}
                                type="button"
                                role="radio"
                                aria-checked={active}
                                disabled={disabled}
                                onClick={() => setQueueGuardOption(opt)}
                                title={
                                  queueMode === "queue"
                                    ? tr(
                                        locale,
                                        "queue 模式不校验 ScreenGuard 或 force",
                                        "queue mode does not accept expected_guard or force",
                                      )
                                    : opt === "expected_guard" && !capabilities.guarded.allowed
                                      ? capabilities.guarded.message
                                      : undefined
                                }
                                className={cx(
                                  "inline-flex h-7 items-center rounded-control px-2 text-micro transition-colors pointer-coarse:h-10",
                                  FOCUS_RING,
                                  disabled
                                    ? "cursor-not-allowed bg-inset text-faint-foreground opacity-50"
                                    : active
                                      ? "bg-surface-selected font-semibold text-foreground shadow-hairline"
                                      : "bg-inset text-muted-foreground hover:bg-surface-hover hover:text-foreground",
                                )}
                              >
                                {label}
                              </button>
                            );
                          })}
                        </div>

                        <div className="flex flex-wrap items-center gap-1.5">
                          <label htmlFor="ar4c-idempotency-key" className="text-micro text-faint-foreground">
                            key:
                          </label>
                          <input
                            id="ar4c-idempotency-key"
                            type="text"
                            value={idempotencyKey}
                            onChange={(e) => setIdempotencyKey(e.target.value)}
                            placeholder="idempotency key (optional/auto)"
                            className={cx(
                              "h-7 w-48 rounded-control border border-surface-border bg-surface px-2 font-mono text-micro text-foreground placeholder:text-faint-foreground pointer-coarse:h-10",
                              FOCUS_RING,
                            )}
                          />
                          <button
                            type="button"
                            onClick={() => setIdempotencyKey(generateQueueIdempotencyKey())}
                            title={tr(locale, "重新生成幂等 Key", "Generate fresh idempotency key")}
                            className={cx(
                              "inline-flex h-7 items-center gap-1 rounded-control bg-inset px-2 text-micro text-muted-foreground hover:bg-surface-hover hover:text-foreground pointer-coarse:h-10",
                              FOCUS_RING,
                            )}
                          >
                            <RefreshCw size={11} />
                            {tr(locale, "换 Key", "New")}
                          </button>
                          <span className="tnum font-mono text-micro text-faint-foreground">
                            {utf8ByteLength(idempotencyKey)}/{MAX_QUEUE_KEY_BYTES}B
                          </span>
                        </div>
                      </div>

                      {!validateQueueKey(idempotencyKey).ok && (
                        <p className="text-micro text-warning">
                          {(() => {
                            const check = validateQueueKey(idempotencyKey);
                            return check.ok ? null : check.message;
                          })()}
                        </p>
                      )}

                      <div className="flex flex-col gap-2 sm:flex-row sm:items-end">
                        <div className="min-w-0 flex-1 space-y-1">
                          <textarea
                            rows={2}
                            value={textDraft}
                            onChange={(e) => setTextDraft(e.target.value)}
                            onKeyDown={(e) => {
                              if ((e.metaKey || e.ctrlKey) && e.key === "Enter" && !queueSubmitting) {
                                e.preventDefault();
                                void handleQueueDispatch();
                              }
                            }}
                            disabled={capabilities.terminalExited && queueMode !== "queue"}
                            placeholder={
                              queueMode === "interrupt"
                                ? tr(
                                    locale,
                                    "可选：输入中断后紧接发送的指令文本（留空则仅发送中断，Ctrl/Cmd + Enter 提交）…",
                                    "Optional follow-up instruction after interrupt (leave empty for pure interrupt, Ctrl/Cmd + Enter)…",
                                  )
                                : tr(
                                    locale,
                                    "输入要通过持久队列派发的指令文本（Ctrl/Cmd + Enter 提交，上限 8192B）…",
                                    "Instruction text to dispatch via persistent queue (Ctrl/Cmd + Enter, max 8192B)…",
                                  )
                            }
                            aria-label={tr(locale, "队列指令文本", "Queue Instruction Text")}
                            className={cx(
                              "min-h-11 w-full resize-y rounded-control border border-surface-border bg-surface px-3 py-2 text-label text-foreground placeholder:text-faint-foreground",
                              FOCUS_RING,
                            )}
                          />
                          <div className="flex items-center justify-between font-mono text-micro text-faint-foreground">
                            <span>
                              {queueMode === "interrupt"
                                ? tr(locale, "interrupt 支持空文本", "interrupt allows empty text")
                                : tr(locale, "非空文本", "non-empty text required")}
                            </span>
                            <span
                              className={cx(
                                "tnum",
                                utf8ByteLength(textDraft) > MAX_QUEUE_TEXT_BYTES && "text-destructive",
                              )}
                            >
                              {utf8ByteLength(textDraft)}/{MAX_QUEUE_TEXT_BYTES} B
                            </span>
                          </div>
                        </div>

                        <button
                          type="button"
                          disabled={
                            queueSubmitting ||
                            (capabilities.terminalExited && queueMode !== "queue") ||
                            (queueMode !== "interrupt" && textDraft.length === 0) ||
                            utf8ByteLength(textDraft) > MAX_QUEUE_TEXT_BYTES ||
                            !validateQueueKey(idempotencyKey).ok ||
                            (queueGuardOption === "expected_guard" && !capabilities.guarded.allowed)
                          }
                          onClick={() => void handleQueueDispatch()}
                          className={cx(
                            "inline-flex h-10 shrink-0 items-center gap-1.5 rounded-control bg-primary px-3.5 text-caption font-semibold text-primary-foreground shadow-btn transition-opacity hover:opacity-90 disabled:cursor-not-allowed disabled:opacity-45 pointer-coarse:h-11",
                            FOCUS_RING,
                          )}
                        >
                          <Send size={13} />
                          {queueSubmitting
                            ? tr(locale, "提交中…", "Sending…")
                            : tr(locale, "派发入队", "Dispatch")}
                        </button>
                      </div>
                    </div>
                  ) : (
                    <>
                      {/* SendText with SendPolicy selector */}
                      <div className="space-y-2">
                        <div className="flex flex-wrap items-center justify-between gap-2">
                          <span className="text-caption font-medium text-foreground">
                            发送文本与策略（TuiAction::SendText）
                          </span>
                          <span className="text-micro text-faint-foreground">
                            {describePolicy(policyMode)}
                          </span>
                        </div>

                        <div className="flex flex-wrap gap-1.5" role="radiogroup" aria-label="发送策略">
                          {SEND_POLICY_OPTIONS.map((opt) => {
                            const needsStyled = isGuardedPolicyMode(opt.mode);
                            const optionDisabled =
                              needsStyled && !capabilities.guarded.allowed;
                            const active = policyMode === opt.mode;
                            return (
                              <button
                                key={opt.mode}
                                type="button"
                                role="radio"
                                aria-checked={active}
                                disabled={optionDisabled}
                                onClick={() => setPolicyMode(opt.mode)}
                                title={
                                  optionDisabled && !capabilities.guarded.allowed
                                    ? capabilities.guarded.message
                                    : opt.hint
                                }
                                className={cx(
                                  "inline-flex h-8 items-center rounded-control px-2.5 text-caption transition-colors pointer-coarse:h-11",
                                  FOCUS_RING,
                                  optionDisabled
                                    ? "cursor-not-allowed bg-inset text-faint-foreground opacity-55"
                                    : active
                                      ? "bg-surface-selected font-semibold text-foreground shadow-hairline"
                                      : "bg-inset text-muted-foreground hover:bg-surface-hover hover:text-foreground",
                                )}
                              >
                                {opt.label}
                              </button>
                            );
                          })}
                        </div>

                        {isGuardedPolicyMode(policyMode) &&
                          !capabilities.guarded.allowed && (
                            <p className="text-micro text-warning">
                              当前所选 guarded 策略在 PlainTextOnly 或非存活终端下禁止发送，请切换非 guarded 策略（如「非阻塞时发送」）。
                            </p>
                          )}

                        <div className="flex flex-col gap-2 sm:flex-row sm:items-end">
                          <textarea
                            rows={2}
                            value={textDraft}
                            onChange={(e) => setTextDraft(e.target.value)}
                            onKeyDown={(e) => {
                              if (
                                (e.metaKey || e.ctrlKey) &&
                                e.key === "Enter" &&
                                !actionSubmitting
                              ) {
                                e.preventDefault();
                                void handleSendText();
                              }
                            }}
                            disabled={!capabilities.canMutate || capabilities.terminalExited}
                            placeholder="输入要注入终端并回车提交的文本（Ctrl/Cmd + Enter 发送）…"
                            aria-label="发送给终端的文本"
                            className={cx(
                              "min-h-11 min-w-0 flex-1 resize-y rounded-control border border-surface-border bg-surface px-3 py-2 text-label text-foreground placeholder:text-faint-foreground",
                              FOCUS_RING,
                            )}
                          />
                          <div className="flex shrink-0 items-center gap-2">
                            <input
                              type="number"
                              min={1}
                              max={120000}
                              value={waitAfterSendMs}
                              onChange={(e) => setWaitAfterSendMs(e.target.value)}
                              placeholder="等待 ms (可选)"
                              aria-label="发送后等待稳定超时毫秒数（可选）"
                              className={cx(
                                "h-10 w-32 rounded-control border border-surface-border bg-surface px-2.5 font-mono text-caption text-foreground placeholder:text-faint-foreground pointer-coarse:h-11",
                                FOCUS_RING,
                              )}
                            />
                            <button
                              type="button"
                              disabled={
                                actionSubmitting ||
                                textDraft.length === 0 ||
                                capabilities.terminalExited ||
                                !activeSnapshot ||
                                (isGuardedPolicyMode(policyMode) &&
                                  !capabilities.guarded.allowed)
                              }
                              onClick={() => void handleSendText()}
                              className={cx(
                                "inline-flex h-10 shrink-0 items-center gap-1.5 rounded-control bg-primary px-3.5 text-caption font-semibold text-primary-foreground shadow-btn transition-opacity hover:opacity-90 disabled:cursor-not-allowed disabled:opacity-45 pointer-coarse:h-11",
                                FOCUS_RING,
                              )}
                            >
                              <Send size={13} />
                              发送文本
                            </button>
                          </div>
                        </div>
                      </div>

                      {/* Guarded SendKeys + Interrupt + WaitSettled */}
                      <div className="space-y-2 border-t border-surface-border pt-3">
                        <div className="flex flex-wrap items-center justify-between gap-2">
                          <span className="text-caption font-medium text-foreground">
                            守卫按键与流程控制（SendKeys / Interrupt / WaitSettled）
                          </span>
                          {capabilities.guarded.allowed ? (
                            <span className="font-mono text-micro text-success">
                              {isValidScreenGuard(capabilities.guarded.guard)
                                ? `expected_guard=${capabilities.guarded.guard}`
                                : "guarded"}
                            </span>
                          ) : (
                            <span className="text-micro text-warning">
                              {capabilities.guarded.reason === "plain_text_only"
                                ? "PlainTextOnly 已禁止 guarded SendKeys"
                                : capabilities.guarded.message}
                            </span>
                          )}
                        </div>

                        <div className="flex flex-wrap items-center gap-1.5">
                          {QUICK_CHORDS.map((chord) => (
                            <button
                              key={chord}
                              type="button"
                              disabled={actionSubmitting || !capabilities.guarded.allowed}
                              onClick={() => void handleSendQuickChords([chord])}
                              className={cx(
                                "inline-flex h-8 min-w-9 items-center justify-center rounded-control border border-surface-border bg-inset px-2 font-mono text-caption font-medium text-foreground transition-colors hover:bg-surface-hover disabled:cursor-not-allowed disabled:opacity-45 pointer-coarse:h-11",
                                FOCUS_RING,
                              )}
                            >
                              {chord}
                            </button>
                          ))}
                        </div>

                        <div className="flex flex-wrap items-center gap-2">
                          <input
                            type="text"
                            value={chordInput}
                            onChange={(e) => setChordInput(e.target.value)}
                            onKeyDown={(e) => {
                              if (e.key === "Enter" && !actionSubmitting) {
                                e.preventDefault();
                                void handleSendCustomChords();
                              }
                            }}
                            disabled={!capabilities.guarded.allowed || actionSubmitting}
                            placeholder="按键序列（空格分隔，如 down enter 或 ctrl+c）"
                            aria-label="自定义 guarded 按键序列"
                            className={cx(
                              "h-9 min-w-48 flex-1 rounded-control border border-surface-border bg-surface px-2.5 font-mono text-caption text-foreground placeholder:text-faint-foreground disabled:opacity-50 pointer-coarse:h-11",
                              FOCUS_RING,
                            )}
                          />
                          <button
                            type="button"
                            disabled={
                              actionSubmitting ||
                              !capabilities.guarded.allowed ||
                              chordInput.trim().length === 0
                            }
                            onClick={() => void handleSendCustomChords()}
                            className={cx(
                              "inline-flex h-9 shrink-0 items-center gap-1.5 rounded-control bg-inset px-3 text-caption font-medium text-foreground shadow-hairline hover:bg-surface-hover disabled:cursor-not-allowed disabled:opacity-45 pointer-coarse:h-11",
                              FOCUS_RING,
                            )}
                          >
                            <CornerDownLeft size={13} />
                            发送按键
                          </button>

                          <button
                            type="button"
                            disabled={
                              actionSubmitting ||
                              !capabilities.canMutate ||
                              capabilities.terminalExited
                            }
                            onClick={() => void handleWaitSettled()}
                            className={cx(
                              "inline-flex h-9 shrink-0 items-center gap-1.5 rounded-control bg-inset px-3 text-caption font-medium text-foreground shadow-hairline hover:bg-surface-hover disabled:cursor-not-allowed disabled:opacity-45 pointer-coarse:h-11",
                              FOCUS_RING,
                            )}
                            title="发送 WaitSettled (timeout=5000ms)"
                          >
                            <Clock size={13} />
                            等待稳定
                          </button>

                          <button
                            type="button"
                            disabled={
                              actionSubmitting ||
                              !capabilities.canMutate ||
                              capabilities.terminalExited
                            }
                            onClick={() => void handleInterrupt()}
                            onBlur={() => setInterruptConfirming(false)}
                            onKeyDown={(e) => {
                              if (e.key === "Escape") setInterruptConfirming(false);
                            }}
                            className={cx(
                              "inline-flex h-9 shrink-0 items-center gap-1.5 rounded-control px-3 text-caption font-semibold shadow-hairline transition-colors disabled:cursor-not-allowed disabled:opacity-45 pointer-coarse:h-11",
                              FOCUS_RING,
                              interruptConfirming
                                ? "bg-fail-tint text-destructive"
                                : "bg-inset text-destructive hover:bg-fail-tint",
                            )}
                            title="发送 Interrupt (timeout=5000ms)；二次点击确认"
                          >
                            <OctagonX size={13} />
                            {interruptConfirming ? "确认中断" : "中断"}
                          </button>
                        </div>
                      </div>
                    </>
                  )}
                </Card>
              )}

              {/* AR-4C Single-Agent Persistent Queue Inspector */}
              <Card>
                <div className="flex flex-wrap items-center justify-between gap-2 px-4 py-2.5">
                  <div className="flex flex-wrap items-center gap-2">
                    <ListOrdered size={14} className="text-muted-foreground" />
                    <span className="text-caption font-semibold text-foreground">
                      {tr(locale, "持久消息队列检查器", "Persistent Queue Inspector")}
                    </span>
                    {queueData && (
                      <>
                        <Badge tone={queueData.queued_count > 0 ? "info" : "neutral"}>
                          {tr(
                            locale,
                            `待投递 ${queueData.queued_count}`,
                            `queued ${queueData.queued_count}`,
                          )}
                        </Badge>
                        <Badge tone="neutral">
                          {tr(locale, `共 ${queueData.count}`, `total ${queueData.count}`)}
                        </Badge>
                      </>
                    )}
                  </div>

                  <div className="flex flex-wrap items-center gap-1.5">
                    <button
                      type="button"
                      onClick={() => setQueueIncludeClosed(false)}
                      className={cx(chip(!queueIncludeClosed), FOCUS_RING)}
                    >
                      {tr(locale, "仅未完结", "Open")}
                    </button>
                    <button
                      type="button"
                      onClick={() => setQueueIncludeClosed(true)}
                      className={cx(chip(queueIncludeClosed), FOCUS_RING)}
                    >
                      {tr(locale, "全部历史", "All")}
                    </button>

                    {!isReadOnly && (
                      <>
                        <label className="inline-flex cursor-pointer items-center gap-1 rounded-control bg-inset px-2 py-1 text-micro text-muted-foreground">
                          <input
                            type="checkbox"
                            checked={drainConfirmForce}
                            onChange={(e) => setDrainConfirmForce(e.target.checked)}
                            disabled={queueSubmitting || capabilities.terminalExited}
                            className="accent-primary"
                          />
                          <span>force</span>
                        </label>
                        <button
                          type="button"
                          disabled={
                            queueSubmitting ||
                            capabilities.terminalExited ||
                            !queueData ||
                            queueData.queued_count === 0
                          }
                          onClick={() => void handleQueueDrain()}
                          title={tr(
                            locale,
                            "排空队头第一条待投递任务（POST /queue/drain）",
                            "Attempt draining head queued item (POST /queue/drain)",
                          )}
                          className={cx(
                            "inline-flex h-7 items-center gap-1 rounded-control bg-inset px-2.5 text-micro font-medium text-foreground shadow-hairline hover:bg-surface-hover disabled:cursor-not-allowed disabled:opacity-45",
                            FOCUS_RING,
                          )}
                        >
                          <Play size={11} />
                          {tr(locale, "排空队头", "Drain Head")}
                        </button>
                      </>
                    )}
                  </div>
                </div>

                <div className="space-y-2 border-t border-surface-border px-4 py-3 text-caption">
                  {scopedQueueState.kind === "forbidden_external" ? (
                    <div className="rounded-control bg-fail-tint px-3 py-2.5 text-destructive">
                      {scopedQueueState.message}
                    </div>
                  ) : scopedQueueState.kind === "unauthorized" ||
                    scopedQueueState.kind === "not_found" ? (
                    <div className="rounded-control bg-fail-tint px-3 py-2.5 text-destructive">
                      {scopedQueueState.message}
                    </div>
                  ) : scopedQueueState.kind === "error" && !queueData ? (
                    <div className="rounded-control bg-fail-tint px-3 py-2.5 text-destructive">
                      {scopedQueueState.message}
                    </div>
                  ) : !queueData ? (
                    <div className="py-4 text-center text-faint-foreground">
                      {tr(locale, "正在加载持久队列…", "Loading persistent queue…")}
                    </div>
                  ) : (
                    <>
                      {scopedQueueState.kind === "error" && (
                        <div className="rounded-control bg-wait-tint px-3 py-2 text-micro text-warning">
                          {scopedQueueState.message}
                        </div>
                      )}

                      {queueData.items.length === 0 ? (
                        <div className="rounded-control bg-inset px-3 py-4 text-center text-muted-foreground">
                          {queueIncludeClosed
                            ? tr(locale, "该终端暂无队列记录", "No queue items found for this terminal")
                            : tr(
                                locale,
                                "当前无排队或投递中的任务（可切换「全部历史」查看已结束项）",
                                "No open queued or delivering items (switch to All to inspect history)",
                              )}
                        </div>
                      ) : (
                        <ul className="space-y-2">
                          {queueData.items.map((item) => {
                            const modeMeta = describeQueueMode(item.mode, locale);
                            const statusMeta = describeQueueStatus(item.status, locale);
                            const leaseView = describeQueueLease(item, queueNowMs, locale);
                            const isEditing =
                              !isReadOnly && editingItemId === item.id && item.status === "queued";
                            const canMoveTop = computeReorderTargetBeforeId(
                              queueData.items,
                              item.id,
                              "top",
                            ).ok;
                            const canMoveUp = computeReorderTargetBeforeId(
                              queueData.items,
                              item.id,
                              "up",
                            ).ok;
                            const canMoveDown = computeReorderTargetBeforeId(
                              queueData.items,
                              item.id,
                              "down",
                            ).ok;
                            const isInspecting =
                              inspectedItem?.address === selectedAddress &&
                              inspectedItem.item?.id === item.id;

                            return (
                              <li
                                key={item.id}
                                className="space-y-2 rounded-control border border-surface-border bg-inset px-3 py-2.5"
                              >
                                <div className="flex flex-wrap items-center justify-between gap-2">
                                  <div className="flex flex-wrap items-center gap-1.5">
                                    <span className="font-mono text-micro font-semibold text-foreground">
                                      #{item.id}
                                    </span>
                                    <Badge tone={statusMeta.tone} dot live={statusMeta.live}>
                                      {statusMeta.label}
                                    </Badge>
                                    <Badge tone={modeMeta.tone}>{modeMeta.label}</Badge>
                                    <span className="font-mono text-micro text-faint-foreground">
                                      pos={item.position} · rev={item.revision}
                                    </span>
                                    {leaseView && (
                                      <Badge tone={leaseView.expired ? "danger" : "warning"}>
                                        {leaseView.label}
                                      </Badge>
                                    )}
                                  </div>

                                  <div className="flex flex-wrap items-center gap-1">
                                    <span
                                      className="max-w-44 truncate rounded bg-surface px-1.5 py-0.5 font-mono text-micro text-faint-foreground"
                                      title={item.idempotency_key}
                                    >
                                      {item.idempotency_key}
                                    </span>
                                    <span className="font-mono text-micro text-faint-foreground">
                                      {relativeTime(item.updated_at_ms)}
                                    </span>
                                  </div>
                                </div>

                                {isEditing ? (
                                  <div className="space-y-1.5">
                                    <textarea
                                      rows={2}
                                      value={editingDraftText}
                                      onChange={(e) => setEditingDraftText(e.target.value)}
                                      aria-label={tr(locale, `编辑队列项 #${item.id}`, `Edit queue item #${item.id}`)}
                                      className={cx(
                                        "w-full resize-y rounded-control border border-surface-border bg-surface px-2.5 py-1.5 text-label text-foreground",
                                        FOCUS_RING,
                                      )}
                                    />
                                    <div className="flex flex-wrap items-center justify-between gap-2">
                                      <span
                                        className={cx(
                                          "font-mono text-micro",
                                          utf8ByteLength(editingDraftText) > MAX_QUEUE_TEXT_BYTES
                                            ? "text-destructive"
                                            : "text-faint-foreground",
                                        )}
                                      >
                                        {utf8ByteLength(editingDraftText)}/{MAX_QUEUE_TEXT_BYTES} B
                                      </span>
                                      <div className="flex items-center gap-1.5">
                                        <button
                                          type="button"
                                          onClick={() => {
                                            setEditingItemId(null);
                                            setEditingDraftText("");
                                          }}
                                          className={cx(
                                            "inline-flex h-7 items-center rounded-control bg-surface px-2.5 text-micro text-muted-foreground hover:bg-surface-hover",
                                            FOCUS_RING,
                                          )}
                                        >
                                          {tr(locale, "放弃", "Cancel")}
                                        </button>
                                        <button
                                          type="button"
                                          disabled={
                                            queueSubmitting ||
                                            editingDraftText.length === 0 ||
                                            utf8ByteLength(editingDraftText) > MAX_QUEUE_TEXT_BYTES
                                          }
                                          onClick={() => void handleQueueEditSave(item.id)}
                                          className={cx(
                                            "inline-flex h-7 items-center rounded-control bg-primary px-2.5 text-micro font-semibold text-primary-foreground hover:opacity-90 disabled:cursor-not-allowed disabled:opacity-45",
                                            FOCUS_RING,
                                          )}
                                        >
                                          {tr(locale, "保存", "Save")}
                                        </button>
                                      </div>
                                    </div>
                                  </div>
                                ) : (
                                  <pre className="max-h-28 overflow-auto whitespace-pre-wrap break-words rounded bg-surface px-2.5 py-1.5 font-mono text-micro text-foreground">
                                    {item.text.length > 0
                                      ? item.text
                                      : tr(locale, "(空文本中断信号)", "(empty interrupt payload)")}
                                  </pre>
                                )}

                                {item.error !== null && (
                                  <div className="break-words rounded bg-fail-tint px-2.5 py-1 font-mono text-micro text-destructive">
                                    {item.error}
                                  </div>
                                )}

                                {!isReadOnly && requeueConfirmItemId === item.id && (
                                  <div
                                    role="alert"
                                    className="flex flex-wrap items-center justify-between gap-2 rounded-control border border-warning/40 bg-wait-tint px-2.5 py-2 text-micro text-warning"
                                  >
                                    <span className="min-w-0 flex-1">
                                      {tr(
                                        locale,
                                        "注意（at-least-once 至少一次投递）：若先前的投递租约仍在后台执行，重新入队可能导致代理重复收到同一消息。",
                                        "Warning (at-least-once delivery): requeuing an in-flight/failed item may duplicate delivery if the prior lease still ran.",
                                      )}
                                    </span>
                                    <div className="flex shrink-0 items-center gap-1.5">
                                      <button
                                        type="button"
                                        onClick={() => setRequeueConfirmItemId(null)}
                                        className="rounded px-2 py-1 text-micro underline hover:opacity-80"
                                      >
                                        {tr(locale, "取消", "Cancel")}
                                      </button>
                                      <button
                                        type="button"
                                        disabled={queueSubmitting}
                                        onClick={() => void handleQueueRequeue(item.id)}
                                        className={cx(
                                          "inline-flex h-7 items-center gap-1 rounded-control border border-warning/50 bg-surface px-2.5 text-micro font-semibold text-warning hover:bg-surface-hover disabled:opacity-45",
                                          FOCUS_RING,
                                        )}
                                      >
                                        <RotateCcw size={11} />
                                        {tr(locale, "确认重入队", "Confirm Requeue")}
                                      </button>
                                    </div>
                                  </div>
                                )}

                                <div className="flex flex-wrap items-center justify-between gap-1.5 pt-0.5">
                                  <button
                                    type="button"
                                    onClick={() => void handleInspectQueueItem(item.id)}
                                    className={cx(
                                      "inline-flex h-7 items-center gap-1 rounded-control px-2 text-micro text-muted-foreground hover:bg-surface-hover hover:text-foreground",
                                      isInspecting ? "bg-surface-selected font-medium text-foreground" : "bg-surface",
                                      FOCUS_RING,
                                    )}
                                  >
                                    <Eye size={11} />
                                    {isInspecting
                                      ? tr(locale, "收起详情", "Hide Detail")
                                      : tr(locale, "详情", "Inspect")}
                                  </button>

                                  {!isReadOnly && (
                                    <div className="flex flex-wrap items-center gap-1">
                                      {item.status === "queued" && (
                                        <>
                                          <button
                                            type="button"
                                            disabled={queueSubmitting || !canMoveTop}
                                            onClick={() => void handleQueueReorder(item.id, "top")}
                                            title={tr(locale, "移动到队首", "Move to top")}
                                            className={cx(
                                              "inline-flex h-7 items-center gap-0.5 rounded-control bg-surface px-2 text-micro text-foreground hover:bg-surface-hover disabled:cursor-not-allowed disabled:opacity-40",
                                              FOCUS_RING,
                                            )}
                                          >
                                            <ChevronsUp size={11} />
                                            {tr(locale, "队首", "Top")}
                                          </button>
                                          <button
                                            type="button"
                                            disabled={queueSubmitting || !canMoveUp}
                                            onClick={() => void handleQueueReorder(item.id, "up")}
                                            title={tr(locale, "上移一位", "Move up")}
                                            aria-label={tr(locale, `上移 #${item.id}`, `Move up #${item.id}`)}
                                            className={cx(
                                              "inline-flex h-7 w-7 items-center justify-center rounded-control bg-surface text-foreground hover:bg-surface-hover disabled:cursor-not-allowed disabled:opacity-40",
                                              FOCUS_RING,
                                            )}
                                          >
                                            <ArrowUp size={11} />
                                          </button>
                                          <button
                                            type="button"
                                            disabled={queueSubmitting || !canMoveDown}
                                            onClick={() => void handleQueueReorder(item.id, "down")}
                                            title={tr(locale, "下移一位", "Move down")}
                                            aria-label={tr(locale, `下移 #${item.id}`, `Move down #${item.id}`)}
                                            className={cx(
                                              "inline-flex h-7 w-7 items-center justify-center rounded-control bg-surface text-foreground hover:bg-surface-hover disabled:cursor-not-allowed disabled:opacity-40",
                                              FOCUS_RING,
                                            )}
                                          >
                                            <ArrowDown size={11} />
                                          </button>
                                          <button
                                            type="button"
                                            disabled={queueSubmitting}
                                            onClick={() => {
                                              setEditingItemId(item.id);
                                              setEditingDraftText(item.text);
                                            }}
                                            className={cx(
                                              "inline-flex h-7 items-center gap-1 rounded-control bg-surface px-2 text-micro text-foreground hover:bg-surface-hover disabled:opacity-40",
                                              FOCUS_RING,
                                            )}
                                          >
                                            <Pencil size={11} />
                                            {tr(locale, "编辑", "Edit")}
                                          </button>
                                          <button
                                            type="button"
                                            disabled={
                                              queueSubmitting ||
                                              capabilities.terminalExited ||
                                              (queueGuardOption === "expected_guard" &&
                                                !capabilities.guarded.allowed)
                                            }
                                            onClick={() => void handleQueuePromote(item.id)}
                                            title={tr(
                                              locale,
                                              "插队置顶并立即尝试直发 (POST /promote)",
                                              "Promote to front & dispatch now (POST /promote)",
                                            )}
                                            className={cx(
                                              "inline-flex h-7 items-center gap-1 rounded-control bg-surface px-2 text-micro font-medium text-foreground hover:bg-surface-hover disabled:cursor-not-allowed disabled:opacity-40",
                                              FOCUS_RING,
                                            )}
                                          >
                                            <Play size={11} />
                                            {tr(locale, "插队直发", "Promote")}
                                          </button>
                                          <button
                                            type="button"
                                            disabled={queueSubmitting}
                                            onClick={() => void handleQueueCancel(item.id)}
                                            title={tr(
                                              locale,
                                              "取消并作废该排队项 (DELETE)",
                                              "Cancel queued item (DELETE)",
                                            )}
                                            className={cx(
                                              "inline-flex h-7 items-center gap-1 rounded-control bg-surface px-2 text-micro text-destructive hover:bg-fail-tint disabled:opacity-40",
                                              FOCUS_RING,
                                            )}
                                          >
                                            <Trash2 size={11} />
                                            {tr(locale, "取消", "Cancel")}
                                          </button>
                                        </>
                                      )}

                                      {(item.status === "delivering" || item.status === "failed") && (
                                        <button
                                          type="button"
                                          disabled={queueSubmitting}
                                          onClick={() => void handleQueueRequeue(item.id)}
                                          title={
                                            leaseView && !leaseView.expired
                                              ? tr(
                                                  locale,
                                                  "当前租约尚未到期，重入队存在重复投递风险",
                                                  "Lease is still active; requeuing may duplicate delivery",
                                                )
                                              : tr(
                                                  locale,
                                                  "重新入队以供再次投递 (POST /requeue)",
                                                  "Requeue for retry (POST /requeue)",
                                                )
                                          }
                                          className={cx(
                                            "inline-flex h-7 items-center gap-1 rounded-control px-2 text-micro font-medium disabled:opacity-40",
                                            leaseView?.expired || item.status === "failed"
                                              ? "bg-wait-tint text-warning hover:opacity-90"
                                              : "bg-surface text-foreground hover:bg-surface-hover",
                                            FOCUS_RING,
                                          )}
                                        >
                                          <RotateCcw size={11} />
                                          {tr(locale, "重入队", "Requeue")}
                                        </button>
                                      )}
                                    </div>
                                  )}
                                </div>

                                {isInspecting && inspectedItem && (
                                  <div className="space-y-1 rounded border border-surface-border bg-surface p-2.5 font-mono text-micro text-muted-foreground">
                                    <div className="flex items-center justify-between gap-2 text-foreground">
                                      <span className="font-semibold">
                                        GET /api/agents/{selectedAddress}/queue/{item.id}
                                      </span>
                                      <button
                                        type="button"
                                        onClick={() => setInspectedItem(null)}
                                        aria-label={tr(locale, "关闭详情", "Close detail")}
                                        className="rounded p-0.5 hover:bg-surface-hover"
                                      >
                                        <X size={12} />
                                      </button>
                                    </div>
                                    <div className="grid grid-cols-1 gap-x-4 gap-y-0.5 sm:grid-cols-2">
                                      <div>agent_id: {inspectedItem.item?.agent_id}</div>
                                      <div>session_id: {inspectedItem.item?.session_id}</div>
                                      <div>principal: {inspectedItem.item?.principal}</div>
                                      <div>
                                        managed_session: {inspectedItem.item?.managed_session_id ?? "—"}
                                      </div>
                                      <div>lease_ms: {inspectedItem.item?.lease_ms}ms</div>
                                      <div>
                                        claimed_at_ms: {inspectedItem.item?.claimed_at_ms ?? "—"}
                                      </div>
                                      <div>
                                        created_at_ms: {inspectedItem.item?.created_at_ms}
                                      </div>
                                      <div>
                                        delivered_at_ms: {inspectedItem.item?.delivered_at_ms ?? "—"}
                                      </div>
                                    </div>
                                  </div>
                                )}
                              </li>
                            );
                          })}
                        </ul>
                      )}

                      {inspectedItem &&
                        inspectedItem.address === selectedAddress &&
                        (inspectedItem.loading || inspectedItem.error) && (
                          <div
                            className={cx(
                              "rounded-control px-3 py-2 text-micro",
                              inspectedItem.error
                                ? "bg-fail-tint text-destructive"
                                : "bg-inset text-muted-foreground",
                            )}
                          >
                            {inspectedItem.error ??
                              tr(locale, "正在加载队列项详情…", "Loading item detail…")}
                          </div>
                        )}
                    </>
                  )}
                </div>
              </Card>

              {/* AR-4A Observability Stream & /proc Subtree Panel */}
              <Card>
                <div className="flex flex-wrap items-center justify-between gap-2 px-4 py-2.5">
                  <div className="flex flex-wrap items-center gap-2">
                    <Activity size={14} className="text-muted-foreground" />
                    <span className="text-caption font-semibold text-foreground">
                      {tr(locale, "实时可观测流与进程树", "Live Observability & Process Tree")}
                    </span>
                    {eventsData && (
                      <>
                        <Badge
                          tone={
                            eventsData.fidelity === "session_enriched"
                              ? "success"
                              : eventsData.fidelity === "control_only"
                                ? "info"
                                : "neutral"
                          }
                        >
                          {eventsData.fidelity}
                        </Badge>
                        {eventsData.cursorResetCount > 0 && (
                          <Badge
                            tone="warning"
                            title={
                              eventsData.lastCursorResetAtMs
                                ? `Last cursor_reset ${relativeTime(eventsData.lastCursorResetAtMs)}`
                                : undefined
                            }
                          >
                            {tr(
                              locale,
                              `游标已重置 ×${eventsData.cursorResetCount}`,
                              `cursor_reset ×${eventsData.cursorResetCount}`,
                            )}
                          </Badge>
                        )}
                      </>
                    )}
                  </div>

                  <div className="flex flex-wrap items-center gap-1.5">
                    {!isReadOnly && (
                      <button
                        type="button"
                        disabled={eventsSyncing}
                        onClick={() => void handleSyncEventsLedger()}
                        title={tr(
                          locale,
                          "立即同步增量事件账本到 PostgreSQL（POST /events/sync）",
                          "Sync incremental observability ledger to PostgreSQL (POST /events/sync)",
                        )}
                        className={cx(
                          "inline-flex h-7 items-center gap-1 rounded-control bg-inset px-2 text-micro font-medium text-foreground shadow-hairline hover:bg-surface-hover disabled:cursor-not-allowed disabled:opacity-45",
                          FOCUS_RING,
                        )}
                      >
                        <Database size={12} />
                        {eventsSyncing
                          ? tr(locale, "同步中…", "Syncing…")
                          : tr(locale, "同步账本", "Sync Ledger")}
                      </button>
                    )}
                    <button
                      type="button"
                      onClick={() => {
                        setObservabilityTab("events");
                        setObservabilityExpanded(true);
                      }}
                      className={cx(chip(observabilityTab === "events"), FOCUS_RING)}
                    >
                      {tr(locale, "活动流", "Events")} ({eventsData?.events.length ?? 0})
                    </button>
                    <button
                      type="button"
                      onClick={() => {
                        setObservabilityTab("procs");
                        setObservabilityExpanded(true);
                      }}
                      className={cx(chip(observabilityTab === "procs"), FOCUS_RING)}
                    >
                      {tr(locale, "进程树", "Process Tree")} (
                      {eventsData?.process_tree?.processes.length ?? 0})
                    </button>
                    <button
                      type="button"
                      onClick={() => setObservabilityExpanded((v) => !v)}
                      aria-expanded={observabilityExpanded}
                      className={cx(
                        "inline-flex h-7 items-center gap-1 rounded-control bg-inset px-2 text-micro text-muted-foreground hover:bg-surface-hover hover:text-foreground",
                        FOCUS_RING,
                      )}
                    >
                      {observabilityExpanded ? <ChevronUp size={13} /> : <ChevronDown size={13} />}
                      {observabilityExpanded
                        ? tr(locale, "收起", "Collapse")
                        : tr(locale, "展开", "Expand")}
                    </button>
                  </div>
                </div>

                {visibleEventsSyncState.kind === "succeeded" && (
                  <div
                    role="status"
                    className="flex flex-wrap items-center justify-between gap-2 border-t border-surface-border bg-ok-tint px-4 py-2 text-micro text-success"
                  >
                    <span>
                      {tr(
                        locale,
                        `账本已同步 (${visibleEventsSyncState.summary.fidelity}): 接收 ${visibleEventsSyncState.summary.received} / 新增 ${visibleEventsSyncState.summary.inserted} / 去重 ${visibleEventsSyncState.summary.deduplicated} · latest_event_id=${visibleEventsSyncState.summary.latest_event_id ?? "—"}`,
                        `Ledger synced (${visibleEventsSyncState.summary.fidelity}): received ${visibleEventsSyncState.summary.received} / inserted ${visibleEventsSyncState.summary.inserted} / deduped ${visibleEventsSyncState.summary.deduplicated} · latest_event_id=${visibleEventsSyncState.summary.latest_event_id ?? "—"}`,
                      )}
                    </span>
                    <button
                      type="button"
                      onClick={() => setEventsSyncState({ kind: "idle" })}
                      className="underline hover:opacity-80"
                    >
                      {tr(locale, "关闭", "Dismiss")}
                    </button>
                  </div>
                )}

                {(visibleEventsSyncState.kind === "forbidden_readonly" ||
                  visibleEventsSyncState.kind === "unauthorized" ||
                  visibleEventsSyncState.kind === "failed") && (
                  <div
                    role="alert"
                    className="flex items-center justify-between gap-2 border-t border-surface-border bg-fail-tint px-4 py-2 text-micro text-destructive"
                  >
                    <span className="break-words">{visibleEventsSyncState.message}</span>
                    <button
                      type="button"
                      onClick={() => setEventsSyncState({ kind: "idle" })}
                      className="shrink-0 underline hover:opacity-80"
                    >
                      {tr(locale, "关闭", "Dismiss")}
                    </button>
                  </div>
                )}

                {observabilityExpanded && (
                  <div className="border-t border-surface-border px-4 py-3 text-caption">
                    {!eventsData ? (
                      <div className="py-4 text-center text-faint-foreground">
                        {eventsState.kind === "loading"
                          ? tr(locale, "正在获取增量可观测事件流…", "Loading incremental observability stream…")
                          : eventsState.kind === "error"
                            ? eventsState.message
                            : tr(locale, "暂无可观测数据", "No observability data")}
                      </div>
                    ) : observabilityTab === "events" ? (
                      <div className="space-y-2">
                        <div className="flex flex-wrap items-center justify-between gap-2 font-mono text-micro text-faint-foreground">
                          <div className="flex flex-wrap items-center gap-1.5">
                            <span>{tr(locale, "观测源", "Sources")}:</span>
                            {eventsData.summary.sources_observed.map((src) => (
                              <Badge key={src} tone="neutral">
                                {src}
                              </Badge>
                            ))}
                          </div>
                          <span>
                            latest_key: {eventsData.latest_key ?? tr(locale, "无（仅屏幕）", "none (screen_only)")}
                            {eventsData.truncated ? " · truncated" : ""}
                          </span>
                        </div>

                        {eventsData.events.length === 0 ? (
                          <div className="rounded-control bg-inset px-3 py-4 text-center text-muted-foreground">
                            {tr(locale, "当前窗口暂无事件记录", "No events in current window")}
                          </div>
                        ) : (
                          <ul className="max-h-72 space-y-1.5 overflow-y-auto pr-1">
                            {[...eventsData.events].reverse().map((ev) => {
                              const view = describeFusedEvent(ev, locale);
                              return (
                                <li
                                  key={ev.canonical_key}
                                  className="flex flex-wrap items-start gap-2 rounded-control bg-inset px-2.5 py-1.5"
                                >
                                  <Badge tone={view.tone}>{view.badge}</Badge>
                                  <div className="min-w-0 flex-1 space-y-0.5">
                                    <div className="break-words text-foreground">{view.text}</div>
                                    {view.detail && (
                                      <div className="truncate font-mono text-micro text-faint-foreground">
                                        {view.detail}
                                      </div>
                                    )}
                                  </div>
                                  <div className="flex shrink-0 items-center gap-1 font-mono text-micro text-faint-foreground">
                                    {ev.origins.map((origin) => (
                                      <span key={origin} className="rounded bg-surface px-1 py-px">
                                        {origin === "native_session"
                                          ? "session"
                                          : origin === "herdr_pty"
                                            ? "pty"
                                            : "ctrl"}
                                      </span>
                                    ))}
                                    {ev.timestamp_ms !== null && (
                                      <span>{relativeTime(ev.timestamp_ms)}</span>
                                    )}
                                  </div>
                                </li>
                              );
                            })}
                          </ul>
                        )}
                      </div>
                    ) : !eventsData.process_tree ? (
                      <div className="rounded-control bg-inset px-3 py-4 text-center text-muted-foreground">
                        {tr(
                          locale,
                          "暂无本地 /proc 进程树遥测（远端联邦终端或进程已退出）。",
                          "No local /proc process tree available (remote federated terminal or exited process).",
                        )}
                      </div>
                    ) : (
                      <div className="space-y-2">
                        <div className="flex flex-wrap items-center gap-3 font-mono text-micro text-muted-foreground">
                          <span>leader PID {eventsData.process_tree.leader_pid}</span>
                          <span>
                            {tr(locale, "进程数", "processes")} {eventsData.process_tree.process_count} (
                            {tr(locale, "子进程", "children")} {eventsData.process_tree.child_count})
                          </span>
                          <span>VmRSS {formatRssKib(eventsData.process_tree.total_rss_kib)}</span>
                          {eventsData.process_tree.active_leaf_command && (
                            <span className="truncate">
                              leaf: {eventsData.process_tree.active_leaf_command}
                            </span>
                          )}
                        </div>
                        <div className="max-h-72 overflow-auto rounded-control border border-surface-border">
                          <table className="w-full border-collapse text-left font-mono text-micro">
                            <thead className="sticky top-0 bg-surface text-faint-foreground">
                              <tr className="border-b border-surface-border">
                                <th className="px-2.5 py-1.5 font-medium">PID</th>
                                <th className="px-2.5 py-1.5 font-medium">PPID</th>
                                <th className="px-2.5 py-1.5 font-medium">State</th>
                                <th className="px-2.5 py-1.5 font-medium">VmRSS</th>
                                <th className="px-2.5 py-1.5 font-medium">comm</th>
                                <th className="px-2.5 py-1.5 font-medium">
                                  {tr(locale, "命令行（已脱敏）", "Command (redacted)")}
                                </th>
                              </tr>
                            </thead>
                            <tbody className="divide-y divide-surface-border/60 bg-inset/40">
                              {eventsData.process_tree.processes.map((proc) => (
                                <tr key={proc.pid}>
                                  <td className="tnum px-2.5 py-1 text-foreground">{proc.pid}</td>
                                  <td className="tnum px-2.5 py-1 text-muted-foreground">{proc.ppid}</td>
                                  <td className="px-2.5 py-1 text-muted-foreground">{proc.state}</td>
                                  <td className="tnum px-2.5 py-1 text-muted-foreground">
                                    {formatRssKib(proc.rss_kib)}
                                  </td>
                                  <td className="px-2.5 py-1 text-foreground">{proc.comm}</td>
                                  <td className="max-w-sm truncate px-2.5 py-1 text-faint-foreground" title={proc.command}>
                                    {proc.command}
                                  </td>
                                </tr>
                              ))}
                            </tbody>
                          </table>
                        </div>
                      </div>
                    )}
                  </div>
                )}
              </Card>
            </div>
          )}
        </section>
      </div>
    </div>
  );
}
