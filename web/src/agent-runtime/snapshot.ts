// Discovery, snapshot, and action state machines plus RBAC capability evaluators.
import type { SessionRole } from "../token.ts";
import type {
  AgentHttpError,
  DiscoveredTerminal,
  TuiAction,
  TuiActionOutcome,
  TuiSnapshot,
} from "./types.ts";

export type AgentDiscoveryState =
  | { kind: "loading"; includeAll: boolean }
  | {
      kind: "ready";
      includeAll: boolean;
      agents: DiscoveredTerminal[];
      refreshedAtMs: number;
    }
  | {
      kind: "unauthorized";
      includeAll: boolean;
      lastReadAtMs: number | null;
    }
  | {
      kind: "forbidden";
      includeAll: boolean;
      lastReadAtMs: number | null;
    }
  | {
      kind: "error";
      includeAll: boolean;
      cause: AgentHttpError["kind"];
      previous: DiscoveredTerminal[] | null;
      lastReadAtMs: number | null;
    };

export type DiscoveryEvent =
  | { type: "fetch_started"; includeAll: boolean }
  | {
      type: "fetch_succeeded";
      includeAll: boolean;
      agents: DiscoveredTerminal[];
      nowMs: number;
    }
  | {
      type: "fetch_failed";
      includeAll: boolean;
      error: AgentHttpError;
    };

export function reduceDiscovery(
  state: AgentDiscoveryState,
  event: DiscoveryEvent,
): AgentDiscoveryState {
  const previous =
    state.kind === "ready" ? state.agents : state.kind === "error" ? state.previous : null;
  const lastReadAtMs =
    state.kind === "ready"
      ? state.refreshedAtMs
      : state.kind === "loading"
        ? null
        : state.lastReadAtMs;
  switch (event.type) {
    case "fetch_started":
      return state.includeAll === event.includeAll
        ? state
        : { kind: "loading", includeAll: event.includeAll };
    case "fetch_succeeded":
      return {
        kind: "ready",
        includeAll: event.includeAll,
        agents: event.agents,
        refreshedAtMs: event.nowMs,
      };
    case "fetch_failed": {
      const k = event.error.kind;
      if (k === "unauthorized")
        return { kind: "unauthorized", includeAll: event.includeAll, lastReadAtMs };
      if (k === "forbidden_origin" || k === "forbidden_readonly" || k === "forbidden_external") {
        return { kind: "forbidden", includeAll: event.includeAll, lastReadAtMs };
      }
      return { kind: "error", includeAll: event.includeAll, cause: k, previous, lastReadAtMs };
    }
  }
}

export type SnapshotLoadState =
  | { kind: "idle" }
  | {
      kind: "loading";
      address: string;
      previous: TuiSnapshot | null;
    }
  | {
      kind: "ready";
      address: string;
      snapshot: TuiSnapshot;
      capturedAtMs: number;
    }
  | {
      kind: "unauthorized";
      address: string;
      message: string;
    }
  | {
      kind: "forbidden_external";
      address: string;
      message: string;
    }
  | {
      kind: "not_found";
      address: string;
      message: string;
    }
  | {
      kind: "error";
      address: string;
      message: string;
      previous: TuiSnapshot | null;
    };

export type SnapshotEvent =
  | { type: "cleared" }
  | { type: "selected"; address: string }
  | {
      type: "fetch_succeeded";
      address: string;
      snapshot: TuiSnapshot;
      nowMs: number;
    }
  | {
      type: "fetch_failed";
      address: string;
      error: AgentHttpError;
    };

function stringArrayEqual(a: readonly string[], b: readonly string[]): boolean {
  return a === b || (a.length === b.length && a.every((v, i) => v === b[i]));
}

function snapshotsEquivalent(a: TuiSnapshot, b: TuiSnapshot): boolean {
  if (a === b) return true;
  if (
    a.guard !== b.guard ||
    a.agent_status !== b.agent_status ||
    a.live_state.state !== b.live_state.state ||
    a.cols !== b.cols ||
    a.rows !== b.rows ||
    a.title !== b.title ||
    a.blocker_visible !== b.blocker_visible ||
    a.choices.length !== b.choices.length ||
    a.fidelity.fidelity !== b.fidelity.fidelity ||
    !stringArrayEqual(a.plain_lines, b.plain_lines)
  )
    return false;
  return (
    a.fidelity.fidelity !== "styled_vt" ||
    b.fidelity.fidelity !== "styled_vt" ||
    stringArrayEqual(a.fidelity.styled_lines, b.fidelity.styled_lines)
  );
}

function previousSnapshotFor(state: SnapshotLoadState, address: string): TuiSnapshot | null {
  if (
    (state.kind === "ready" || state.kind === "loading" || state.kind === "error") &&
    state.address === address
  ) {
    return state.kind === "ready" ? state.snapshot : state.previous;
  }
  return null;
}

export function reduceSnapshot(state: SnapshotLoadState, event: SnapshotEvent): SnapshotLoadState {
  switch (event.type) {
    case "cleared":
      return { kind: "idle" };
    case "selected":
      if (state.kind === "ready" && state.address === event.address) return state;
      return {
        kind: "loading",
        address: event.address,
        previous: previousSnapshotFor(state, event.address),
      };
    case "fetch_succeeded":
      if (
        state.kind === "ready" &&
        state.address === event.address &&
        snapshotsEquivalent(state.snapshot, event.snapshot)
      ) {
        if (event.nowMs === state.capturedAtMs || event.nowMs - state.capturedAtMs < 15_000)
          return state;
        return {
          kind: "ready",
          address: event.address,
          snapshot: state.snapshot,
          capturedAtMs: event.nowMs,
        };
      }
      return {
        kind: "ready",
        address: event.address,
        snapshot: event.snapshot,
        capturedAtMs: event.nowMs,
      };
    case "fetch_failed": {
      const { kind, message } = event.error;
      if (kind === "unauthorized") return { kind: "unauthorized", address: event.address, message };
      if (kind === "forbidden_external" || kind === "forbidden_origin")
        return { kind: "forbidden_external", address: event.address, message };
      if (kind === "not_found") return { kind: "not_found", address: event.address, message };
      return {
        kind: "error",
        address: event.address,
        message,
        previous: previousSnapshotFor(state, event.address),
      };
    }
  }
}

export type ConflictRefreshPhase = "refreshing" | "refreshed" | "refresh_failed";

export type ActionSubmissionState =
  | { kind: "idle" }
  | {
      kind: "submitting";
      address: string;
      action: TuiAction;
    }
  | {
      kind: "succeeded";
      address: string;
      action: TuiAction;
      outcome: TuiActionOutcome;
      completedAtMs: number;
    }
  | {
      kind: "conflict_guard_mismatch";
      address: string;
      attemptedAction: TuiAction;
      staleGuard: string | null;
      reportedGuard: string | null;
      message: string;
      refreshPhase: ConflictRefreshPhase;
      freshGuard: string | null;
    }
  | {
      kind: "blocked_unobservable_selection";
      address: string;
      message: string;
    }
  | {
      kind: "forbidden_readonly";
      address: string;
      message: string;
    }
  | {
      kind: "unauthorized";
      address: string;
      message: string;
    }
  | {
      kind: "failed";
      address: string;
      message: string;
    };

export type ActionEvent =
  | { type: "reset" }
  | {
      type: "submit_started";
      address: string;
      action: TuiAction;
    }
  | {
      type: "submit_succeeded";
      address: string;
      action: TuiAction;
      outcome: TuiActionOutcome;
      nowMs: number;
    }
  | {
      type: "submit_failed";
      address: string;
      action: TuiAction;
      error: AgentHttpError;
    }
  | {
      type: "conflict_snapshot_refreshed";
      address: string;
      freshGuard: string;
    }
  | { type: "conflict_snapshot_refresh_failed"; address: string };

function guardFromAction(action: TuiAction): string | null {
  if (action.action === "send_text" && action.policy.kind === "only_if")
    return action.policy.expected_guard;
  return action.action === "send_keys" ? (action.expected_guard ?? null) : null;
}

export function reduceAction(
  state: ActionSubmissionState,
  event: ActionEvent,
): ActionSubmissionState {
  switch (event.type) {
    case "reset":
      return { kind: "idle" };
    case "submit_started":
      return { kind: "submitting", address: event.address, action: event.action };
    case "submit_succeeded":
      return {
        kind: "succeeded",
        address: event.address,
        action: event.action,
        outcome: event.outcome,
        completedAtMs: event.nowMs,
      };
    case "submit_failed": {
      const { error: err, address, action } = event;
      if (err.kind === "guard_mismatch") {
        return {
          kind: "conflict_guard_mismatch",
          address,
          attemptedAction: action,
          staleGuard: err.expectedGuard ?? guardFromAction(action),
          reportedGuard: err.actualGuard,
          message: err.message,
          refreshPhase: "refreshing",
          freshGuard: err.actualGuard,
        };
      }
      if (err.kind === "unobservable_selection")
        return { kind: "blocked_unobservable_selection", address, message: err.message };
      if (
        err.kind === "forbidden_readonly" ||
        err.kind === "forbidden_external" ||
        err.kind === "forbidden_origin"
      ) {
        return { kind: "forbidden_readonly", address, message: err.message };
      }
      if (err.kind === "unauthorized")
        return { kind: "unauthorized", address, message: err.message };
      return { kind: "failed", address, message: err.message };
    }
    case "conflict_snapshot_refreshed":
      return state.kind === "conflict_guard_mismatch" && state.address === event.address
        ? { ...state, refreshPhase: "refreshed", freshGuard: event.freshGuard }
        : state;
    case "conflict_snapshot_refresh_failed":
      return state.kind === "conflict_guard_mismatch" && state.address === event.address
        ? { ...state, refreshPhase: "refresh_failed" }
        : state;
  }
}

export function visibleAgentsForRole(
  agents: readonly DiscoveredTerminal[],
  role: SessionRole,
): DiscoveredTerminal[] {
  return role.kind === "viewer"
    ? agents.filter((a) => a.origin.kind === "spawn_managed")
    : [...agents];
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
  | {
      allowed: false;
      reason: Exclude<GuardedDisableReason, "none">;
      message: string;
    };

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

export function withStaleGuard(capabilities: ActionCapabilities): ActionCapabilities {
  return capabilities.guarded.allowed
    ? {
        ...capabilities,
        guarded: { allowed: false, reason: "stale_after_action", message: STALE_AFTER_ACTION_MSG },
      }
    : capabilities;
}

export type BuildRefusal = { ok: false; message: string; staleGuard?: true };

export function guardRefusal(
  guarded: Extract<GuardedCapability, { allowed: false }>,
): BuildRefusal {
  return guarded.reason === "stale_after_action"
    ? { ok: false, message: guarded.message, staleGuard: true }
    : { ok: false, message: guarded.message };
}

export function evaluateActionCapabilities(
  role: SessionRole,
  serverReadOnlyRefused: boolean,
  snapshotState: SnapshotLoadState,
  selectedAddress: string | null,
): ActionCapabilities {
  const snapshot = snapshotFromState(snapshotState, selectedAddress);
  const terminalExited = snapshot !== null && snapshot.live_state.state === "exited";
  const selectionObservable = snapshot !== null && snapshot.fidelity.fidelity === "styled_vt";
  if (role.kind === "viewer" || serverReadOnlyRefused) {
    return {
      canMutate: false,
      readOnlyReason: VIEWER_READONLY_MSG,
      terminalExited,
      selectionObservable,
      guarded: { allowed: false, reason: "viewer_readonly", message: VIEWER_READONLY_MSG },
    };
  }
  if (!snapshot) {
    return {
      canMutate: false,
      readOnlyReason: null,
      terminalExited: false,
      selectionObservable: false,
      guarded: {
        allowed: false,
        reason: "no_snapshot",
        message: "正在等待终端实时快照加载完成后才能操作。",
      },
    };
  }
  if (terminalExited) {
    return {
      canMutate: false,
      readOnlyReason: null,
      terminalExited: true,
      selectionObservable,
      guarded: {
        allowed: false,
        reason: "terminal_exited",
        message: "目标终端进程已退出，无法发送输入或按键。",
      },
    };
  }
  if (!selectionObservable) {
    return {
      canMutate: true,
      readOnlyReason: null,
      terminalExited: false,
      selectionObservable: false,
      guarded: { allowed: false, reason: "plain_text_only", message: PLAIN_TEXT_GUARDED_MSG },
    };
  }
  return {
    canMutate: true,
    readOnlyReason: null,
    terminalExited: false,
    selectionObservable: true,
    guarded: { allowed: true, guard: snapshot.guard },
  };
}

export function snapshotFromState(
  state: SnapshotLoadState,
  selectedAddress: string | null,
): TuiSnapshot | null {
  if (selectedAddress === null) return null;
  if (state.kind === "ready")
    return state.address === selectedAddress && state.snapshot.address === selectedAddress
      ? state.snapshot
      : null;
  if (state.kind === "loading" || state.kind === "error") {
    return state.address === selectedAddress && state.previous?.address === selectedAddress
      ? state.previous
      : null;
  }
  return null;
}
