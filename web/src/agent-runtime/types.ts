// Wire-level Agent Runtime domain types shared by the fetch client, the
// reducers, and the view-model helpers.

// ---------------------------------------------------------------------------
// Wire Domain Types (mirroring crates/spawn-core/src/tui.rs & agent_events.rs)
// ---------------------------------------------------------------------------

export type AgentStatus = "idle" | "working" | "blocked" | "unknown";

export type SessionFileFormat =
  | "claude_jsonl"
  | "codex_rollout_jsonl"
  | "agy_full_jsonl"
  | "opencode_jsonl"
  | "generic_jsonl";

export type SessionDiscoveryMethod =
  | "process_open_fd"
  | "process_env_and_cwd"
  | "driver_hint";

export type DiscoveryConfidence =
  | "exact_fd"
  | "matched_metadata"
  | "heuristic_recent";

export interface SessionAttachment {
  path: string;
  format: SessionFileFormat;
  method: SessionDiscoveryMethod;
  confidence: DiscoveryConfidence;
  native_session_id: string | null;
  cwd: string | null;
}

export type SessionDiscoveryStatus =
  | {
      status: "attached";
      method: SessionDiscoveryMethod;
      confidence: DiscoveryConfidence;
    }
  | { status: "no_live_pid" }
  | { status: "remote_terminal_unscanned" }
  | { status: "no_matching_session_file"; scanned_roots: number }
  | { status: "read_failed"; reason: string };

export interface TerminalTelemetrySummary {
  process_count: number;
  child_count: number;
  total_rss_kib: number;
  active_command: string | null;
  discovery_status: SessionDiscoveryStatus;
  session_bytes: number | null;
  session_mtime_ms: number | null;
}

export type EventOrigin = "herdr_pty" | "native_session" | "spawn_control";

export type EventFidelity = "screen_only" | "control_only" | "session_enriched";

export type ObservabilitySource =
  | "herdr_pty"
  | "native_session"
  | "spawn_control"
  | "proc_tree"
  | "osc7501";

export interface ProcessNode {
  pid: number;
  ppid: number;
  comm: string;
  state: string;
  rss_kib: number;
  command: string;
}

export interface ProcessTreeTelemetry {
  leader_pid: number;
  process_count: number;
  child_count: number;
  total_rss_kib: number;
  active_leaf_command: string | null;
  processes: ProcessNode[];
}

export interface InFlightTool {
  tool_call_id: string | null;
  tool_name: string;
  summary: string;
  started_at_ms: number | null;
}

export interface UsageTotals {
  last_model: string | null;
  input_tokens: number;
  output_tokens: number;
  cache_read_tokens: number;
  cache_write_tokens: number;
}

export type AgentHealth =
  | { health: "healthy" }
  | { health: "busy" }
  | { health: "blocked"; rule: string }
  | { health: "stalled"; silent_ms: number }
  | { health: "erroring"; error_count: number }
  | { health: "degraded"; reason: string }
  | { health: "exited" };

export interface AgentObservabilitySummary {
  health: AgentHealth;
  discovery_status: SessionDiscoveryStatus;
  sources_observed: ObservabilitySource[];
  turn_count: number;
  tool_call_count: number;
  tool_error_count: number;
  error_count: number;
  blocked_count: number;
  in_flight_tools: InFlightTool[];
  usage_totals: UsageTotals;
  first_event_at_ms: number | null;
  last_event_at_ms: number | null;
  last_tool_name: string | null;
  last_error: string | null;
}

export type FusedEventKind =
  | {
      kind: "session_meta";
      engine: string | null;
      cli_version: string | null;
      cwd: string | null;
      model: string | null;
    }
  | { kind: "turn_started"; turn_id: string | null }
  | {
      kind: "turn_completed";
      turn_id: string | null;
      duration_ms: number | null;
      error: string | null;
    }
  | { kind: "user_input"; summary: string }
  | { kind: "thinking"; summary: string; duration_ms: number | null }
  | { kind: "assistant_message"; summary: string }
  | {
      kind: "tool_started";
      tool_call_id: string | null;
      tool_name: string;
      summary: string;
    }
  | {
      kind: "tool_completed";
      tool_call_id: string | null;
      tool_name: string;
      ok: boolean;
      duration_ms: number | null;
      summary: string;
    }
  | {
      kind: "usage_recorded";
      model: string | null;
      input_tokens: number;
      output_tokens: number;
      cache_read_tokens: number;
      cache_write_tokens: number;
      cumulative: boolean;
    }
  | { kind: "prompt_blocked"; rule: string; choices_count: number }
  | { kind: "process_state"; status: string; rule: string | null }
  | { kind: "error_observed"; message: string };

export interface FusedAgentEvent {
  canonical_key: string;
  timestamp_ms: number | null;
  fidelity: EventFidelity;
  origins: EventOrigin[];
  kind: FusedEventKind;
  session_id: string | null;
  terminal_address: string | null;
}

export interface FusedEventsReport {
  address: string;
  engine: string | null;
  session: SessionAttachment | null;
  fidelity: EventFidelity;
  summary: AgentObservabilitySummary;
  process_tree: ProcessTreeTelemetry | null;
  latest_key: string | null;
  cursor_reset: boolean;
  count: number;
  truncated: boolean;
  events: FusedAgentEvent[];
}
// ---------------------------------------------------------------------------
// AR-4C Persistent Agent Queue & Observation Ledger Wire Types
// (mirroring crates/spawn-core/src/agent_queue.rs)
// ---------------------------------------------------------------------------
export type AgentQueueMode = "auto" | "steer" | "queue" | "interrupt";

export type AgentQueueStatus =
  | "queued"
  | "delivering"
  | "delivered"
  | "cancelled"
  | "failed";

export interface AgentQueueItem {
  id: number;
  terminal_address: string;
  agent_id: string;
  session_id: string;
  managed_session_id: string | null;
  idempotency_key: string;
  mode: AgentQueueMode;
  text: string;
  position: number;
  status: AgentQueueStatus;
  principal: string;
  revision: number;
  error: string | null;
  created_at_ms: number;
  updated_at_ms: number;
  claimed_at_ms: number | null;
  lease_ms: number;
  delivered_at_ms: number | null;
}

export interface AgentQueueList {
  address: string;
  count: number;
  queued_count: number;
  items: AgentQueueItem[];
}

export interface AgentQueueDispatchRequest {
  mode: AgentQueueMode;
  text?: string;
  key?: string;
  expected_guard?: string;
  force?: boolean;
}

export interface AgentQueueEditRequest {
  text: string;
}

export interface AgentQueueReorderRequest {
  before_id: number | null;
}

export interface AgentQueueReorderResult {
  item: AgentQueueItem;
  items: AgentQueueItem[];
}

export interface AgentQueuePromoteRequest {
  expected_guard?: string;
  force?: boolean;
}

export interface AgentQueueDrainRequest {
  expected_guard?: string;
  force?: boolean;
}

export interface AgentEventsSyncRequest {
  limit?: number;
  after_key?: string;
}

export interface AgentQueueDispatchOutcome {
  item: AgentQueueItem;
  replayed: boolean;
  dispatched: boolean;
  delivery: TuiActionOutcome | null;
  interrupt: TuiActionOutcome | null;
}

export interface AgentQueueDrainOutcome {
  drained: boolean;
  reason: string | null;
  item: AgentQueueItem | null;
  delivery: TuiActionOutcome | null;
}

export interface AgentLedgerSyncSummary {
  address: string;
  agent_id: string;
  session_id: string;
  fidelity: EventFidelity;
  received: number;
  inserted: number;
  deduplicated: number;
  latest_key: string | null;
  latest_event_id: number | null;
}

export type TerminalOrigin =
  | {
      kind: "spawn_managed";
      owner_session: string;
      terminal_name: string;
      workspace: string | null;
    }
  | { kind: "external" };

export type AgentCarrier =
  | { kind: "herdr_terminal" }
  | {
      kind: "tmux_pane";
      socket?: string | null;
      pane_id: string;
      target?: string | null;
    }
  | {
      kind: "t3_thread";
      thread_id: string;
      link?: string | null;
    }
  | {
      kind: "bare_process";
      start_id?: string | null;
      entrypoint?: string | null;
    }
  | {
      kind: "container_process";
      runtime: string;
      container: string;
    };

export type AgentControlMode =
  | { mode: "full_pty" }
  | { mode: "observe_only"; reason?: string | null }
  | { mode: "observe_with_ttyd"; target_kind: string };

export type ExitCause =
  | { kind: "code"; code: number }
  | { kind: "signal"; signal: number }
  | { kind: "lost"; reason: string | null };

export type TerminalLiveState =
  | { state: "live"; pid: number | null }
  | { state: "exited"; cause: ExitCause };

export interface DiscoveredTerminal {
  address: string;
  machine: string | null;
  name: string | null;
  origin: TerminalOrigin;
  carrier?: AgentCarrier;
  control_mode?: AgentControlMode;
  state: TerminalLiveState;
  cwd: string;
  title: string;
  argv: string[];
  labels: Record<string, string>;
  cols: number;
  rows: number;
  agent: string | null;
  agent_status: AgentStatus;
  session?: SessionAttachment | null;
  telemetry?: TerminalTelemetrySummary | null;
  turn: number;
  keep: boolean;
}

export interface AgentsListResponse {
  agents: DiscoveredTerminal[];
  count: number;
}

export type ReadMode =
  | { mode: "screen" }
  | { mode: "history" }
  | { mode: "stitched" }
  | { mode: "other"; detail: string };

export interface CursorPos {
  row: number;
  col: number;
}

export type SnapshotFidelity =
  | {
      fidelity: "styled_vt";
      cursor: CursorPos | null;
      alt_screen: boolean;
      styled_lines: string[];
    }
  | {
      fidelity: "plain_text_only";
      read_mode: ReadMode;
      complete: boolean;
      why: string | null;
    };

export interface TuiChoice {
  index: number | null;
  label: string;
  selected: boolean;
  line_index: number;
}

export interface TuiSnapshot {
  address: string;
  cols: number;
  rows: number;
  live_state: TerminalLiveState;
  title: string | null;
  fidelity: SnapshotFidelity;
  plain_lines: string[];
  agent: string | null;
  agent_status: AgentStatus;
  rule: string | null;
  blocker_visible: boolean;
  choices: TuiChoice[];
  guard: string;
}

export type StatusPrecondition = "idle" | "working";

export type SendPolicy =
  | { kind: "when_unblocked" }
  | { kind: "force_even_if_blocked" }
  | { kind: "only_if"; expected_guard: string; status?: StatusPrecondition }
  | { kind: "only_if_idle" }
  | { kind: "only_if_working" };

export type TuiAction =
  | {
      action: "send_text";
      text: string;
      policy: SendPolicy;
      wait_timeout_ms?: number;
    }
  | {
      action: "send_keys";
      keys: string[];
      expected_guard?: string;
    }
  | {
      action: "interrupt";
      timeout_ms?: number;
    }
  | {
      action: "wait_settled";
      after_turn?: number;
      output_contains?: string;
      timeout_ms: number;
    };

export type InterruptOutcome =
  | { outcome: "stopped" }
  | { outcome: "exited" }
  | { outcome: "still_working" }
  | { outcome: "unreported" }
  | { outcome: "other"; raw: string };

export type WaitReason =
  | { kind: "status" }
  | { kind: "exit"; cause: ExitCause }
  | { kind: "output" }
  | { kind: "timeout" }
  | { kind: "not_started" }
  | { kind: "children" }
  | { kind: "message"; from: string | null }
  | { kind: "other"; raw: string; ended: boolean };

export type TuiActionOutcome =
  | {
      outcome_kind: "text_sent";
      status: string | null;
      turn: number;
      started: boolean | null;
    }
  | {
      outcome_kind: "keys_sent";
      status: string | null;
      turn: number;
    }
  | {
      outcome_kind: "interrupted";
      outcome: InterruptOutcome;
      key_sent: string | null;
    }
  | {
      outcome_kind: "waited";
      terminal: string;
      reason: WaitReason;
      status: string | null;
      turn: number;
    };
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

export type AgentResult<T> =
  | { ok: true; data: T }
  | { ok: false; error: AgentHttpError };

export interface AgentResponseLike {
  ok: boolean;
  status: number;
  headers: { get(name: string): string | null };
  json(): Promise<unknown>;
  arrayBuffer(): Promise<ArrayBuffer>;
}

export type AgentFetch = (
  url: string,
  init: RequestInit,
) => Promise<AgentResponseLike>;

export interface AgentEtagEntry<T> {
  etag: string;
  data: T;
}
