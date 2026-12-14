// Fused Agent Events state machine and view-model selection.
import { MAX_RETAINED_AGENT_EVENTS } from "./constants.ts";
import {
  pickAddressData,
  terminalFetchFailure,
  type TerminalAccessErrorState,
} from "./snapshot.ts";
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
  | TerminalAccessErrorState
  | { kind: "error"; address: string; message: string; previous: AgentEventsViewData | null };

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
  prev: readonly FusedAgentEvent[],
  incoming: readonly FusedAgentEvent[],
  maxEvents: number,
): FusedAgentEvent[] {
  const cap = Math.max(1, maxEvents);
  const merged = [...prev];
  const idx = new Map<string, number>(merged.map((e, i) => [e.canonical_key, i]));
  for (const ev of incoming) {
    const pos = idx.get(ev.canonical_key);
    if (pos !== undefined) merged[pos] = ev;
    else {
      idx.set(ev.canonical_key, merged.length);
      merged.push(ev);
    }
  }
  return merged.length <= cap ? merged : merged.slice(merged.length - cap);
}

export const sameJsonValue = (a: unknown, b: unknown): boolean =>
  a === b || JSON.stringify(a) === JSON.stringify(b);

const prevFor = (state: AgentEventsLoadState, address: string): AgentEventsViewData | null =>
  (state.kind === "ready" || state.kind === "loading" || state.kind === "error") &&
  state.address === address
    ? state.kind === "ready"
      ? state.data
      : state.previous
    : null;

export function reduceAgentEvents(
  state: AgentEventsLoadState,
  action: AgentEventsAction,
): AgentEventsLoadState {
  if (action.type === "cleared") return { kind: "idle" };
  if (action.type === "selected") {
    if (state.kind === "ready" && state.address === action.address) return state;
    return {
      kind: "loading",
      address: action.address,
      previous:
        (state.kind === "loading" || state.kind === "error") && state.address === action.address
          ? state.previous
          : null,
    };
  }
  if (action.type === "fetch_succeeded") {
    if (action.report.address !== action.address) return state;
    const prev = prevFor(state, action.address);
    const replace = action.requestedAfterKey === null || action.report.cursor_reset || !prev;
    const nextEvents = mergeFusedEvents(
      replace ? [] : prev.events,
      action.report.events,
      action.maxEvents ?? MAX_RETAINED_AGENT_EVENTS,
    );
    const nextLatestKey =
      action.report.latest_key ?? (replace ? null : (prev?.latest_key ?? null));
    if (
      state.kind === "ready" &&
      prev &&
      !action.report.cursor_reset &&
      !action.report.events.length &&
      nextLatestKey === prev.latest_key &&
      action.report.fidelity === prev.fidelity &&
      action.report.engine === prev.engine &&
      action.report.truncated === prev.truncated &&
      action.nowMs - prev.refreshedAtMs < 15_000 &&
      sameJsonValue(prev.summary, action.report.summary) &&
      sameJsonValue(prev.process_tree, action.report.process_tree) &&
      sameJsonValue(prev.session, action.report.session)
    )
      return state;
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
        cursorResetCount: (prev?.cursorResetCount ?? 0) + (action.report.cursor_reset ? 1 : 0),
        lastCursorResetAtMs: action.report.cursor_reset
          ? action.nowMs
          : (prev?.lastCursorResetAtMs ?? null),
        refreshedAtMs: action.nowMs,
      },
    };
  }
  return (
    terminalFetchFailure(action.address, action.error) ?? {
      kind: "error",
      address: action.address,
      message: action.error.message,
      previous: prevFor(state, action.address),
    }
  );
}

export const eventsDataFromState = (
  state: AgentEventsLoadState,
  selectedAddress: string | null,
): AgentEventsViewData | null =>
  pickAddressData(state, selectedAddress, (s) => (s.kind === "ready" ? s.data : null));
