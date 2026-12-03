// Discovery, snapshot, and action state machines, plus the fail-closed
// RBAC visibility and action-capability evaluators.

import type { SessionRole } from "../token.ts";
import type {
  AgentHttpError,
  DiscoveredTerminal,
  TuiAction,
  TuiActionOutcome,
  TuiSnapshot,
} from "./types.ts";

// ---------------------------------------------------------------------------
// Closed Discriminated Union State Machines (Zero Boolean Combinatorial Bloat)
// ---------------------------------------------------------------------------

export type AgentDiscoveryState =
  | { kind: "loading"; includeAll: boolean }
  | {
      kind: "ready";
      includeAll: boolean;
      agents: DiscoveredTerminal[];
      refreshedAtMs: number;
    }
  /** Refused (401, or any 403): no earlier list is shown, and when it was
   * last read is kept (null when never). */
  | { kind: "unauthorized"; includeAll: boolean; lastReadAtMs: number | null }
  | { kind: "forbidden"; includeAll: boolean; lastReadAtMs: number | null }
  | {
      kind: "error";
      includeAll: boolean;
      /** The failure's kind: what the page words it by, never the server's
       * text. */
      cause: AgentHttpError["kind"];
      previous: DiscoveredTerminal[] | null;
      /** When `previous` was read; null when nothing was. */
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
  | { type: "fetch_failed"; includeAll: boolean; error: AgentHttpError };

export function reduceDiscovery(
  state: AgentDiscoveryState,
  event: DiscoveryEvent,
): AgentDiscoveryState {
  const previous =
    state.kind === "ready"
      ? state.agents
      : state.kind === "error"
        ? state.previous
        : null;
  const lastReadAtMs =
    state.kind === "ready" ? state.refreshedAtMs : state.kind === "loading" ? null : state.lastReadAtMs;
  switch (event.type) {
    case "fetch_started":
      // A read again of the same list keeps what is known of it: its last
      // answer, or its failure and when it was last read.
      if (state.includeAll === event.includeAll) {
        return state;
      }
      return { kind: "loading", includeAll: event.includeAll };
    case "fetch_succeeded":
      return {
        kind: "ready",
        includeAll: event.includeAll,
        agents: event.agents,
        refreshedAtMs: event.nowMs,
      };
    case "fetch_failed":
      if (event.error.kind === "unauthorized") {
        return { kind: "unauthorized", includeAll: event.includeAll, lastReadAtMs };
      }
      if (
        event.error.kind === "forbidden_origin" ||
        event.error.kind === "forbidden_readonly" ||
        event.error.kind === "forbidden_external"
      ) {
        return { kind: "forbidden", includeAll: event.includeAll, lastReadAtMs };
      }
      return {
        kind: "error",
        includeAll: event.includeAll,
        cause: event.error.kind,
        previous,
        lastReadAtMs,
      };
  }
}

export type SnapshotLoadState =
  | { kind: "idle" }
  | { kind: "loading"; address: string; previous: TuiSnapshot | null }
  | {
      kind: "ready";
      address: string;
      snapshot: TuiSnapshot;
      capturedAtMs: number;
    }
  | { kind: "unauthorized"; address: string; message: string }
  | { kind: "forbidden_external"; address: string; message: string }
  | { kind: "not_found"; address: string; message: string }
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
  | { type: "fetch_failed"; address: string; error: AgentHttpError };

function stringArrayEqual(a: readonly string[], b: readonly string[]): boolean {
  if (a === b) return true;
  if (a.length !== b.length) return false;
  for (let i = 0; i < a.length; i += 1) {
    if (a[i] !== b[i]) return false;
  }
  return true;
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
  ) {
    return false;
  }
  if (a.fidelity.fidelity === "styled_vt" && b.fidelity.fidelity === "styled_vt") {
    return stringArrayEqual(a.fidelity.styled_lines, b.fidelity.styled_lines);
  }
  return true;
}

export function reduceSnapshot(
  state: SnapshotLoadState,
  event: SnapshotEvent,
): SnapshotLoadState {
  switch (event.type) {
    case "cleared":
      return { kind: "idle" };
    case "selected": {
      const sameTarget =
        (state.kind === "ready" || state.kind === "loading" || state.kind === "error") &&
        state.address === event.address;
      const previous = sameTarget
        ? state.kind === "ready"
          ? state.snapshot
          : state.previous
        : null;
      if (state.kind === "ready" && state.address === event.address) {
        return state;
      }
      return { kind: "loading", address: event.address, previous };
    }
    case "fetch_succeeded": {
      if (
        state.kind === "ready" &&
        state.address === event.address &&
        snapshotsEquivalent(state.snapshot, event.snapshot)
      ) {
        if (event.nowMs === state.capturedAtMs || event.nowMs - state.capturedAtMs < 15_000) {
          return state;
        }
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
    }
    case "fetch_failed": {
      if (event.error.kind === "unauthorized") {
        return {
          kind: "unauthorized",
          address: event.address,
          message: event.error.message,
        };
      }
      if (event.error.kind === "forbidden_external" || event.error.kind === "forbidden_origin") {
        return {
          kind: "forbidden_external",
          address: event.address,
          message: event.error.message,
        };
      }
      if (event.error.kind === "not_found") {
        return {
          kind: "not_found",
          address: event.address,
          message: event.error.message,
        };
      }
      const samePrevious =
        (state.kind === "ready" || state.kind === "loading" || state.kind === "error") &&
        state.address === event.address
          ? state.kind === "ready"
            ? state.snapshot
            : state.previous
          : null;
      return {
        kind: "error",
        address: event.address,
        message: event.error.message,
        previous: samePrevious,
      };
    }
  }
}

export type ConflictRefreshPhase = "refreshing" | "refreshed" | "refresh_failed";

export type ActionSubmissionState =
  | { kind: "idle" }
  | { kind: "submitting"; address: string; action: TuiAction }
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
  | { kind: "blocked_unobservable_selection"; address: string; message: string }
  | { kind: "forbidden_readonly"; address: string; message: string }
  | { kind: "unauthorized"; address: string; message: string }
  | { kind: "failed"; address: string; message: string };

export type ActionEvent =
  | { type: "reset" }
  | { type: "submit_started"; address: string; action: TuiAction }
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
  | { type: "conflict_snapshot_refreshed"; address: string; freshGuard: string }
  | { type: "conflict_snapshot_refresh_failed"; address: string };

function guardFromAction(action: TuiAction): string | null {
  if (action.action === "send_text" && action.policy.kind === "only_if") {
    return action.policy.expected_guard;
  }
  if (action.action === "send_keys") {
    return action.expected_guard ?? null;
  }
  return null;
}

export function reduceAction(
  state: ActionSubmissionState,
  event: ActionEvent,
): ActionSubmissionState {
  switch (event.type) {
    case "reset":
      return { kind: "idle" };
    case "submit_started":
      return {
        kind: "submitting",
        address: event.address,
        action: event.action,
      };
    case "submit_succeeded":
      return {
        kind: "succeeded",
        address: event.address,
        action: event.action,
        outcome: event.outcome,
        completedAtMs: event.nowMs,
      };
    case "submit_failed": {
      const err = event.error;
      if (err.kind === "guard_mismatch") {
        return {
          kind: "conflict_guard_mismatch",
          address: event.address,
          attemptedAction: event.action,
          staleGuard: err.expectedGuard ?? guardFromAction(event.action),
          reportedGuard: err.actualGuard,
          message: err.message,
          refreshPhase: "refreshing",
          freshGuard: err.actualGuard,
        };
      }
      if (err.kind === "unobservable_selection") {
        return {
          kind: "blocked_unobservable_selection",
          address: event.address,
          message: err.message,
        };
      }
      if (err.kind === "forbidden_readonly" || err.kind === "forbidden_external" || err.kind === "forbidden_origin") {
        return {
          kind: "forbidden_readonly",
          address: event.address,
          message: err.message,
        };
      }
      if (err.kind === "unauthorized") {
        return {
          kind: "unauthorized",
          address: event.address,
          message: err.message,
        };
      }
      return {
        kind: "failed",
        address: event.address,
        message: err.message,
      };
    }
    case "conflict_snapshot_refreshed":
      if (
        state.kind === "conflict_guard_mismatch" &&
        state.address === event.address
      ) {
        return {
          ...state,
          refreshPhase: "refreshed",
          freshGuard: event.freshGuard,
        };
      }
      return state;
    case "conflict_snapshot_refresh_failed":
      if (
        state.kind === "conflict_guard_mismatch" &&
        state.address === event.address
      ) {
        return {
          ...state,
          refreshPhase: "refresh_failed",
        };
      }
      return state;
  }
}

// ---------------------------------------------------------------------------
// RBAC Visibility & Fail-Closed Action Capability Evaluators
// ---------------------------------------------------------------------------

/** Client-side defense-in-depth mirror of `DiscoveryScope::SpawnManagedOnly`.
 * Note: `?all=true` controls `include_exited` on the server while External
 * visibility is strictly governed by the caller's RBAC principal. */
export function visibleAgentsForRole(
  agents: readonly DiscoveredTerminal[],
  role: SessionRole,
): DiscoveredTerminal[] {
  if (role.kind === "viewer") {
    return agents.filter((agent) => agent.origin.kind === "spawn_managed");
  }
  return [...agents];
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

/** `capabilities` with its guard withheld as stale: the snapshot still says
 * what the terminal is, so what reads no screen goes out as before, and
 * nothing guarded is bound to a guard from before an answered action. */
export function withStaleGuard(capabilities: ActionCapabilities): ActionCapabilities {
  if (!capabilities.guarded.allowed) return capabilities;
  return {
    ...capabilities,
    guarded: { allowed: false, reason: "stale_after_action", message: STALE_AFTER_ACTION_MSG },
  };
}

/** Why a builder made no request. `staleGuard` marks the one refusal a fresh
 * snapshot lifts by itself: the request needs the screen guard, and the guard
 * held is from before an answered action (`stale_after_action`). */
export type BuildRefusal = { ok: false; message: string; staleGuard?: true };

/** The refusal of a request that needs the guard `guarded` withholds. */
export function guardRefusal(guarded: Extract<GuardedCapability, { allowed: false }>): BuildRefusal {
  return guarded.reason === "stale_after_action"
    ? { ok: false, message: guarded.message, staleGuard: true }
    : { ok: false, message: guarded.message };
}

/** Compute exact action permissions for the currently selected snapshot & role. */
export function evaluateActionCapabilities(
  role: SessionRole,
  serverReadOnlyRefused: boolean,
  snapshotState: SnapshotLoadState,
  selectedAddress: string | null,
): ActionCapabilities {
  const snapshot = snapshotFromState(snapshotState, selectedAddress);
  const terminalExited = snapshot !== null && snapshot.live_state.state === "exited";
  const selectionObservable =
    snapshot !== null && snapshot.fidelity.fidelity === "styled_vt";

  if (role.kind === "viewer" || serverReadOnlyRefused) {
    return {
      canMutate: false,
      readOnlyReason: VIEWER_READONLY_MSG,
      terminalExited,
      selectionObservable,
      guarded: {
        allowed: false,
        reason: "viewer_readonly",
        message: VIEWER_READONLY_MSG,
      },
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

  if (snapshot.fidelity.fidelity !== "styled_vt") {
    return {
      canMutate: true,
      readOnlyReason: null,
      terminalExited: false,
      selectionObservable: false,
      guarded: {
        allowed: false,
        reason: "plain_text_only",
        message: PLAIN_TEXT_GUARDED_MSG,
      },
    };
  }

  return {
    canMutate: true,
    readOnlyReason: null,
    terminalExited: false,
    selectionObservable: true,
    guarded: {
      allowed: true,
      guard: snapshot.guard,
    },
  };
}

export function snapshotFromState(
  state: SnapshotLoadState,
  selectedAddress: string | null,
): TuiSnapshot | null {
  if (selectedAddress === null) return null;
  if (state.kind === "ready") {
    return state.address === selectedAddress &&
      state.snapshot.address === selectedAddress
      ? state.snapshot
      : null;
  }
  if (state.kind === "loading" || state.kind === "error") {
    return state.address === selectedAddress &&
      state.previous !== null &&
      state.previous.address === selectedAddress
      ? state.previous
      : null;
  }
  return null;
}
