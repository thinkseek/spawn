// Fused Agent Events state machine and view-model selection.

import { MAX_RETAINED_AGENT_EVENTS } from "./constants.ts";
import type {
  AgentHttpError,
  AgentObservabilitySummary,
  EventFidelity,
  FusedAgentEvent,
  FusedEventsReport,
  ProcessTreeTelemetry,
  SessionAttachment,
} from "./types.ts";

export interface AgentEventsViewData {
  address: string;
  engine: string | null;
  session: SessionAttachment | null;
  fidelity: EventFidelity;
  summary: AgentObservabilitySummary;
  process_tree: ProcessTreeTelemetry | null;
  latest_key: string | null;
  events: FusedAgentEvent[];
  truncated: boolean;
  cursorResetCount: number;
  lastCursorResetAtMs: number | null;
  refreshedAtMs: number;
}

export type AgentEventsLoadState =
  | { kind: "idle" }
  | { kind: "loading"; address: string; previous: AgentEventsViewData | null }
  | { kind: "ready"; address: string; data: AgentEventsViewData }
  | { kind: "unauthorized"; address: string; message: string }
  | { kind: "forbidden_external"; address: string; message: string }
  | { kind: "not_found"; address: string; message: string }
  | {
      kind: "error";
      address: string;
      message: string;
      previous: AgentEventsViewData | null;
    };

export type AgentEventsAction =
  | { type: "cleared" }
  | { type: "selected"; address: string }
  | {
      type: "fetch_succeeded";
      address: string;
      requestedAfterKey: string | null;
      report: FusedEventsReport;
      nowMs: number;
      maxEvents?: number;
    }
  | { type: "fetch_failed"; address: string; error: AgentHttpError };

function mergeFusedEvents(
  previous: readonly FusedAgentEvent[],
  incoming: readonly FusedAgentEvent[],
  maxEvents: number,
): FusedAgentEvent[] {
  const cap = Math.max(1, maxEvents);
  const merged = [...previous];
  const indexByKey = new Map<string, number>();
  for (let i = 0; i < merged.length; i += 1) {
    indexByKey.set(merged[i].canonical_key, i);
  }
  for (const ev of incoming) {
    const existingIdx = indexByKey.get(ev.canonical_key);
    if (existingIdx !== undefined) {
      merged[existingIdx] = ev;
    } else {
      indexByKey.set(ev.canonical_key, merged.length);
      merged.push(ev);
    }
  }
  if (merged.length <= cap) return merged;
  return merged.slice(merged.length - cap);
}

export function sameJsonValue(a: unknown, b: unknown): boolean {
  if (a === b) return true;
  return JSON.stringify(a) === JSON.stringify(b);
}

export function reduceAgentEvents(
  state: AgentEventsLoadState,
  action: AgentEventsAction,
): AgentEventsLoadState {
  switch (action.type) {
    case "cleared":
      return { kind: "idle" };
    case "selected": {
      if (state.kind === "ready" && state.address === action.address) {
        return state;
      }
      const sameTarget =
        (state.kind === "loading" || state.kind === "error") &&
        state.address === action.address;
      const previous = sameTarget ? state.previous : null;
      return { kind: "loading", address: action.address, previous };
    }
    case "fetch_succeeded": {
      if (action.report.address !== action.address) {
        return state;
      }
      const prevData =
        (state.kind === "ready" ||
          state.kind === "loading" ||
          state.kind === "error") &&
        state.address === action.address
          ? state.kind === "ready"
            ? state.data
            : state.previous
          : null;
      const maxEvents = action.maxEvents ?? MAX_RETAINED_AGENT_EVENTS;
      const replaceWindow =
        action.requestedAfterKey === null ||
        action.report.cursor_reset ||
        prevData === null;
      const nextEvents = mergeFusedEvents(
        replaceWindow ? [] : prevData.events,
        action.report.events,
        maxEvents,
      );
      const nextLatestKey =
        action.report.latest_key !== null
          ? action.report.latest_key
          : replaceWindow
            ? null
            : (prevData?.latest_key ?? null);
      const cursorResetCount =
        (prevData?.cursorResetCount ?? 0) + (action.report.cursor_reset ? 1 : 0);
      const lastCursorResetAtMs = action.report.cursor_reset
        ? action.nowMs
        : (prevData?.lastCursorResetAtMs ?? null);

      if (
        state.kind === "ready" &&
        prevData !== null &&
        !action.report.cursor_reset &&
        action.report.events.length === 0 &&
        nextLatestKey === prevData.latest_key &&
        action.report.fidelity === prevData.fidelity &&
        action.report.engine === prevData.engine &&
        action.report.truncated === prevData.truncated &&
        action.nowMs - prevData.refreshedAtMs < 15_000 &&
        sameJsonValue(prevData.summary, action.report.summary) &&
        sameJsonValue(prevData.process_tree, action.report.process_tree) &&
        sameJsonValue(prevData.session, action.report.session)
      ) {
        return state;
      }

      return {
        kind: "ready",
        address: action.address,
        data: {
          address: action.address,
          engine: action.report.engine,
          session: action.report.session,
          fidelity: action.report.fidelity,
          summary: action.report.summary,
          process_tree: action.report.process_tree,
          latest_key: nextLatestKey,
          events: nextEvents,
          truncated: action.report.truncated,
          cursorResetCount,
          lastCursorResetAtMs,
          refreshedAtMs: action.nowMs,
        },
      };
    }
    case "fetch_failed": {
      if (action.error.kind === "unauthorized") {
        return {
          kind: "unauthorized",
          address: action.address,
          message: action.error.message,
        };
      }
      if (
        action.error.kind === "forbidden_external" ||
        action.error.kind === "forbidden_origin"
      ) {
        return {
          kind: "forbidden_external",
          address: action.address,
          message: action.error.message,
        };
      }
      if (action.error.kind === "not_found") {
        return {
          kind: "not_found",
          address: action.address,
          message: action.error.message,
        };
      }
      const samePrevious =
        (state.kind === "ready" ||
          state.kind === "loading" ||
          state.kind === "error") &&
        state.address === action.address
          ? state.kind === "ready"
            ? state.data
            : state.previous
          : null;
      return {
        kind: "error",
        address: action.address,
        message: action.error.message,
        previous: samePrevious,
      };
    }
  }
}

export function eventsDataFromState(
  state: AgentEventsLoadState,
  selectedAddress: string | null,
): AgentEventsViewData | null {
  if (selectedAddress === null) return null;
  if (state.kind === "ready") {
    return state.address === selectedAddress &&
      state.data.address === selectedAddress
      ? state.data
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
