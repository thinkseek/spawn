// Wire-level Agent Runtime domain types derived from validators plus request/HTTP types.
import type * as V from "./validators.ts";

export type SessionAttachment = ReturnType<typeof V.parseSessionAttachment>;
export type SessionDiscoveryStatus = ReturnType<typeof V.parseDiscoveryStatus>;
export type TerminalOrigin = ReturnType<typeof V.parseTerminalOrigin>;
export type TerminalLiveState = ReturnType<typeof V.parseLiveState>;
export type DiscoveredTerminal = ReturnType<typeof V.parseDiscoveredTerminal>;
export type AgentStatus = DiscoveredTerminal["agent_status"];
export type AgentsListResponse = ReturnType<typeof V.parseAgentsListResponse>;

export type TuiSnapshot = ReturnType<typeof V.parseTuiSnapshot>;
export type TuiChoice = TuiSnapshot["choices"][number];

export type TuiActionOutcome = ReturnType<typeof V.parseTuiActionOutcome>;

export type ProcessTreeTelemetry = ReturnType<typeof V.parseProcessTree>;
export type AgentHealth = ReturnType<typeof V.parseAgentHealth>;
export type AgentObservabilitySummary = ReturnType<typeof V.parseObservabilitySummary>;

export type FusedEventsReport = ReturnType<typeof V.parseFusedEventsReport>;
export type FusedAgentEvent = FusedEventsReport["events"][number];
export type EventFidelity = FusedEventsReport["fidelity"];

export type AgentQueueItem = ReturnType<typeof V.parseAgentQueueItem>;
export type AgentQueueMode = AgentQueueItem["mode"];
export type AgentQueueStatus = AgentQueueItem["status"];
export type AgentQueueList = ReturnType<typeof V.parseAgentQueueList>;
export type AgentQueueReorderResult = ReturnType<typeof V.parseAgentQueueReorderResult>;
export type AgentQueueDispatchOutcome = ReturnType<typeof V.parseAgentQueueDispatchOutcome>;
export type AgentQueueDrainOutcome = ReturnType<typeof V.parseAgentQueueDrainOutcome>;

export interface AgentQueueDispatchRequest {
  mode: AgentQueueMode;
  text?: string;
  key?: string;
  expected_guard?: string;
  force?: boolean;
}
export interface AgentQueuePromoteRequest {
  expected_guard?: string;
  force?: boolean;
}
export interface AgentQueueDrainRequest {
  expected_guard?: string;
  force?: boolean;
}

export type StatusPrecondition = "idle" | "working";
export type SendPolicy =
  | { kind: "when_unblocked" }
  | { kind: "force_even_if_blocked" }
  | { kind: "only_if"; expected_guard: string; status?: StatusPrecondition }
  | { kind: "only_if_idle" }
  | { kind: "only_if_working" };

export type TuiAction =
  | { action: "send_text"; text: string; policy: SendPolicy; wait_timeout_ms?: number }
  | { action: "send_keys"; keys: string[]; expected_guard?: string }
  | { action: "interrupt"; timeout_ms?: number }
  | { action: "wait_settled"; after_turn?: number; output_contains?: string; timeout_ms: number };

export type AgentHttpError =
  | { kind: "unauthorized"; message: string }
  | { kind: "forbidden_readonly"; message: string }
  | { kind: "forbidden_external"; message: string }
  | { kind: "forbidden_origin"; message: string }
  | { kind: "not_found"; message: string }
  | {
      kind: "guard_mismatch";
      message: string;
      expectedGuard: string | null;
      actualGuard: string | null;
    }
  | { kind: "unobservable_selection"; message: string }
  | { kind: "idempotency_conflict"; message: string }
  | { kind: "state_conflict"; message: string }
  | { kind: "bad_request"; message: string }
  | { kind: "unavailable"; message: string }
  | { kind: "network"; message: string };

export type AgentResult<T> = { ok: true; data: T } | { ok: false; error: AgentHttpError };

export interface AgentResponseLike {
  ok: boolean;
  status: number;
  headers: { get(name: string): string | null };
  json(): Promise<unknown>;
  arrayBuffer(): Promise<ArrayBuffer>;
}

export type AgentFetch = (url: string, init: RequestInit) => Promise<AgentResponseLike>;

export interface AgentEtagEntry<T> {
  etag: string;
  data: T;
}
