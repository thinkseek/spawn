// Discovery, snapshot, and action state machines plus RBAC capability evaluators.
import type { SessionRole } from "../token.ts";
import type {
  AgentHttpError,
  DiscoveredTerminal,
  TuiSnapshot,
} from "./types.ts";

type AddrMsg<K extends string> = { kind: K; address: string; message: string };

export type TerminalAccessErrorState = AddrMsg<"unauthorized" | "forbidden_external" | "not_found">;

export const isForbiddenErrorKind = (k: AgentHttpError["kind"]): boolean =>
  k === "forbidden_readonly" || k === "forbidden_external" || k === "forbidden_origin";

export function terminalFetchFailure(
  address: string,
  error: AgentHttpError,
): TerminalAccessErrorState | null {
  const kind =
    error.kind === "unauthorized" || error.kind === "not_found"
      ? error.kind
      : error.kind === "forbidden_external" || error.kind === "forbidden_origin"
        ? "forbidden_external"
        : null;
  return kind ? { kind, address, message: error.message } : null;
}

export type AgentDiscoveryState =
  | { kind: "loading"; includeAll: boolean }
  | { kind: "ready"; includeAll: boolean; agents: DiscoveredTerminal[]; refreshedAtMs: number }
  | { kind: "unauthorized"; includeAll: boolean; lastReadAtMs: number | null }
  | { kind: "forbidden"; includeAll: boolean; lastReadAtMs: number | null }
  | {
      kind: "error";
      includeAll: boolean;
      cause: AgentHttpError["kind"];
      previous: DiscoveredTerminal[] | null;
      lastReadAtMs: number | null;
    };

export type DiscoveryEvent =
  | { type: "fetch_started"; includeAll: boolean }
  | { type: "fetch_succeeded"; includeAll: boolean; agents: DiscoveredTerminal[]; nowMs: number }
  | { type: "fetch_failed"; includeAll: boolean; error: AgentHttpError };

export function reduceDiscovery(
  state: AgentDiscoveryState,
  event: DiscoveryEvent,
): AgentDiscoveryState {
  const { includeAll } = event;
  if (event.type === "fetch_started")
    return state.includeAll === includeAll ? state : { kind: "loading", includeAll };
  if (event.type === "fetch_succeeded")
    return { kind: "ready", includeAll, agents: event.agents, refreshedAtMs: event.nowMs };
  const lastReadAtMs =
    state.kind === "ready"
      ? state.refreshedAtMs
      : state.kind === "loading"
        ? null
        : state.lastReadAtMs;
  const k = event.error.kind;
  if (k === "unauthorized") return { kind: "unauthorized", includeAll, lastReadAtMs };
  if (isForbiddenErrorKind(k)) return { kind: "forbidden", includeAll, lastReadAtMs };
  const previous =
    state.kind === "ready" ? state.agents : state.kind === "error" ? state.previous : null;
  return { kind: "error", includeAll, cause: k, previous, lastReadAtMs };
}

export type SnapshotLoadState =
  | { kind: "idle" }
  | { kind: "loading"; address: string; previous: TuiSnapshot | null }
  | { kind: "ready"; address: string; snapshot: TuiSnapshot; capturedAtMs: number }
  | TerminalAccessErrorState
  | { kind: "error"; address: string; message: string; previous: TuiSnapshot | null };

export type SnapshotEvent =
  | { type: "cleared" }
  | { type: "selected"; address: string }
  | { type: "fetch_succeeded"; address: string; snapshot: TuiSnapshot; nowMs: number }
  | { type: "fetch_failed"; address: string; error: AgentHttpError };

const sameStrings = (a: readonly string[], b: readonly string[]) =>
  a === b || (a.length === b.length && a.every((v, i) => v === b[i]));

function snapshotsEquivalent(a: TuiSnapshot, b: TuiSnapshot): boolean {
  if (a === b) return true;
  if (
    a.guard !== b.guard ||
    a.agent_status !== b.agent_status ||
    a.agent_phase !== b.agent_phase ||
    a.live_state.state !== b.live_state.state ||
    a.cols !== b.cols ||
    a.rows !== b.rows ||
    a.title !== b.title ||
    a.blocker_visible !== b.blocker_visible ||
    a.choices.length !== b.choices.length ||
    a.t3_json !== b.t3_json ||
    a.fidelity.fidelity !== b.fidelity.fidelity ||
    !sameStrings(a.plain_lines, b.plain_lines)
  )
    return false;
  return (
    a.fidelity.fidelity !== "styled_vt" ||
    b.fidelity.fidelity !== "styled_vt" ||
    sameStrings(a.fidelity.styled_lines, b.fidelity.styled_lines)
  );
}

const previousSnapshotFor = (state: SnapshotLoadState, address: string): TuiSnapshot | null =>
  (state.kind === "ready" || state.kind === "loading" || state.kind === "error") &&
  state.address === address
    ? state.kind === "ready"
      ? state.snapshot
      : state.previous
    : null;

export function reduceSnapshot(state: SnapshotLoadState, event: SnapshotEvent): SnapshotLoadState {
  if (event.type === "cleared") return { kind: "idle" };
  if (event.type === "selected") {
    if (state.kind === "ready" && state.address === event.address) return state;
    return { kind: "loading", address: event.address, previous: previousSnapshotFor(state, event.address) };
  }
  if (event.type === "fetch_succeeded") {
    if (
      state.kind === "ready" &&
      state.address === event.address &&
      snapshotsEquivalent(state.snapshot, event.snapshot)
    ) {
      return event.nowMs === state.capturedAtMs || event.nowMs - state.capturedAtMs < 15_000
        ? state
        : { kind: "ready", address: event.address, snapshot: state.snapshot, capturedAtMs: event.nowMs };
    }
    return { kind: "ready", address: event.address, snapshot: event.snapshot, capturedAtMs: event.nowMs };
  }
  return (
    terminalFetchFailure(event.address, event.error) ?? {
      kind: "error",
      address: event.address,
      message: event.error.message,
      previous: previousSnapshotFor(state, event.address),
    }
  );
}

export const isViewerVisibleAgent = (
  a: Pick<DiscoveredTerminal, "origin" | "agent" | "labels">,
): boolean =>
  a.origin.kind === "spawn_managed" ||
  a.labels?.["spawn.source"] === "t3_code" ||
  a.labels?.["spawn.source"] === "pa_wal" ||
  Boolean(a.agent?.trim());

export const visibleAgentsForRole = (
  agents: readonly DiscoveredTerminal[],
  role: SessionRole,
): DiscoveredTerminal[] =>
  role.kind === "viewer" ? agents.filter(isViewerVisibleAgent) : [...agents];

export interface HomeAgentCountSummary {
  running: number;
  idle: number;
  waiting_human: number;
  total: number;
  items: readonly { session_id: string }[];
}

export function mergeLiveAgentsIntoSummary<T extends HomeAgentCountSummary>(
  summary: T,
  liveTerminals: readonly DiscoveredTerminal[] | null,
  role: SessionRole,
): T {
  if (!liveTerminals || liveTerminals.length === 0) return summary;
  const knownSessions = new Set(summary.items.map((a) => a.session_id));
  const seenAddresses = new Set<string>();
  let { running, idle, waiting_human, total } = summary;
  let changed = false;
  for (const t of visibleAgentsForRole(liveTerminals, role)) {
    if (t.state.state !== "live" || !isViewerVisibleAgent(t)) continue;
    if (t.labels?.["spawn_role"] === "node_guardian") continue;
    if (seenAddresses.has(t.address)) continue;
    const owner = t.origin.kind === "spawn_managed" ? t.origin.owner_session : null;
    const labelSid = t.labels?.["spawn_session_id"];
    if ((owner && knownSessions.has(owner)) || (labelSid && knownSessions.has(labelSid))) {
      seenAddresses.add(t.address);
      continue;
    }
    seenAddresses.add(t.address);
    total += 1;
    changed = true;
    const phase = t.agent_phase;
    if (
      phase === "waiting_input" ||
      phase === "waiting_approval" ||
      phase === "rate_limited" ||
      phase === "error"
    ) {
      waiting_human += 1;
    } else if (phase === "working" || (!phase && t.agent_status === "working")) {
      running += 1;
    } else if (phase === "idle" || (!phase && t.agent_status === "idle")) {
      idle += 1;
    } else if (!phase && t.agent_status === "blocked") {
      waiting_human += 1;
    }
  }
  return changed ? { ...summary, running, idle, waiting_human, total } : summary;
}

export type GuardedDisableReason =
  | "none"
  | "viewer_readonly"
  | "no_snapshot"
  | "terminal_exited"
  | "plain_text_only"
  | "stale_after_action";

export type GuardedCapability =
  | { allowed: true; guard: string }
  | { allowed: false; reason: Exclude<GuardedDisableReason, "none">; message: string };

export interface ActionCapabilities {
  canMutate: boolean;
  readOnlyReason: string | null;
  terminalExited: boolean;
  selectionObservable: boolean;
  guarded: GuardedCapability;
}

const VIEWER_READONLY_MSG =
  "当前为 ReadOnlyViewer 只读会话：仅支持观察 Spawn 受管终端，所有变更操作已禁用。";
export const PLAIN_TEXT_GUARDED_MSG =
  "PlainTextOnly 快照缺少 SGR 反显与光标保真度，依赖当前选择/画面的 guarded 动作（only_if / SendKeys）已在 UI 与服务端同时禁止。";
const STALE_AFTER_ACTION_MSG =
  "上一个动作之后的屏幕快照尚未刷新成功，现有 Guard 属于动作之前的屏幕：带 Guard 的动作未发送。请等待下一次快照刷新，或点击「刷新」后重试。";

export const withStaleGuard = (capabilities: ActionCapabilities): ActionCapabilities =>
  capabilities.guarded.allowed
    ? {
        ...capabilities,
        guarded: { allowed: false, reason: "stale_after_action", message: STALE_AFTER_ACTION_MSG },
      }
    : capabilities;

export type BuildRefusal = { ok: false; message: string; staleGuard?: true };

export const guardRefusal = (
  guarded: Extract<GuardedCapability, { allowed: false }>,
): BuildRefusal =>
  guarded.reason === "stale_after_action"
    ? { ok: false, message: guarded.message, staleGuard: true }
    : { ok: false, message: guarded.message };

export function evaluateActionCapabilities(
  role: SessionRole,
  serverReadOnlyRefused: boolean,
  snapshotState: SnapshotLoadState,
  selectedAddress: string | null,
): ActionCapabilities {
  const snapshot = snapshotFromState(snapshotState, selectedAddress);
  const terminalExited = snapshot !== null && snapshot.live_state.state === "exited";
  const selectionObservable = snapshot !== null && snapshot.fidelity.fidelity === "styled_vt";
  const blocked = (
    reason: Exclude<GuardedDisableReason, "none">,
    message: string,
    readOnlyReason: string | null = null,
  ): ActionCapabilities => ({
    canMutate: false,
    readOnlyReason,
    terminalExited,
    selectionObservable,
    guarded: { allowed: false, reason, message },
  });
  if (role.kind === "viewer" || serverReadOnlyRefused) {
    return blocked("viewer_readonly", VIEWER_READONLY_MSG, VIEWER_READONLY_MSG);
  }
  if (!snapshot) {
    return blocked("no_snapshot", "正在等待终端实时快照加载完成后才能操作。");
  }
  if (terminalExited) {
    return blocked("terminal_exited", "目标终端进程已退出，无法发送输入或按键。");
  }
  return {
    canMutate: true,
    readOnlyReason: null,
    terminalExited: false,
    selectionObservable,
    guarded: selectionObservable
      ? { allowed: true, guard: snapshot.guard }
      : { allowed: false, reason: "plain_text_only", message: PLAIN_TEXT_GUARDED_MSG },
  };
}

export function pickAddressData<S extends { kind: string }, T extends { address: string }>(
  state: S,
  selectedAddress: string | null,
  fromReady: (s: S) => T | null,
): T | null {
  if (!selectedAddress) return null;
  const s = state as unknown as { address?: string; previous?: T | null };
  if (s.address !== selectedAddress) return null;
  const val =
    state.kind === "ready"
      ? fromReady(state)
      : state.kind === "loading" || state.kind === "error"
        ? (s.previous ?? null)
        : null;
  return val?.address === selectedAddress ? val : null;
}

export const snapshotFromState = (
  state: SnapshotLoadState,
  selectedAddress: string | null,
): TuiSnapshot | null =>
  pickAddressData(state, selectedAddress, (s) => (s.kind === "ready" ? s.snapshot : null));
