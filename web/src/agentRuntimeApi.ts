// Browser HTTP client wrapper for global Agent Runtime endpoints (Wave-AR AR-3 / AR-4A / AR-4C).
// Connects pure fetch helpers in `./agentRuntime.ts` with the dashboard's
// shared Bearer token headers, ETag cache, and 401 auth gate signaling.

import {
  AttachTicketHttpError,
  attachTicketPath,
  parseAttachTicketResponse,
  type AttachMode,
  type AttachTicketResponse,
} from "./agentAttach.ts";
import {
  apiHeaders,
  getAuthEpoch,
  getServeToken,
  reportUnauthorizedStatus,
  subscribeAuthEpoch,
  subscribeAuthSync,
} from "./api.ts";
import {
  recordReadCancel,
  recordReadFailure,
  recordReadStart,
  recordReadSuccess,
} from "./linkHealth.ts";
import {
  loadSnapshots,
  removeSnapshot,
  saveSnapshot,
  tokenScope,
  type SnapshotStorageLike,
} from "./snapshotCache.ts";
import { isAbortError } from "./token.ts";
import {
  agentEventsUrl,
  agentQueueListUrl,
  deleteAgentQueueItemWithFetch,
  fetchAgentsWithFetch,
  fetchAgentEventsWithFetch,
  fetchAgentQueueListWithFetch,
  fetchAgentSnapshotWithFetch,
  parseAgentsListResponse,
  patchAgentQueueItemWithFetch,
  postAgentActionWithFetch,
  postAgentQueueDispatchWithFetch,
  postAgentQueueDrainWithFetch,
  postAgentQueuePromoteWithFetch,
  postAgentQueueReorderWithFetch,
  postAgentQueueRequeueWithFetch,
  terminalCarrier,
  terminalControlMode,
  validateTerminalAddress,
  type AgentCarrier,
  type AgentControlMode,
  type AgentEtagEntry,
  type AgentFetch,
  type AgentQueueDispatchOutcome,
  type AgentQueueDispatchRequest,
  type AgentQueueDrainOutcome,
  type AgentQueueDrainRequest,
  type AgentQueueItem,
  type AgentQueueList,
  type AgentQueuePromoteRequest,
  type AgentQueueReorderResult,
  type AgentResult,
  type AgentsListResponse,
  type FusedEventsReport,
  type TuiAction,
  type TuiActionOutcome,
  type TuiSnapshot,
} from "./agentRuntime.ts";

const listEtagCache = new Map<string, AgentEtagEntry<AgentsListResponse>>();
const snapshotEtagCache = new Map<string, AgentEtagEntry<TuiSnapshot>>();
const eventsEtagCache = new Map<string, AgentEtagEntry<FusedEventsReport>>();
const queueListEtagCache = new Map<string, AgentEtagEntry<AgentQueueList>>();
const queueItemEtagCache = new Map<string, AgentEtagEntry<AgentQueueItem>>();
const MAX_BOUNDED_ETAG_ENTRIES = 32;

function pruneBoundedUrlEtagCache<T>(
  cache: Map<string, AgentEtagEntry<T>>,
  targetUrl: string,
  replacePrefix?: string,
): void {
  if (replacePrefix) {
    for (const cachedKey of Array.from(cache.keys())) {
      if (
        (cachedKey === replacePrefix || cachedKey.startsWith(`${replacePrefix}?`)) &&
        cachedKey !== targetUrl
      ) {
        cache.delete(cachedKey);
      }
    }
  }
  while (cache.size >= MAX_BOUNDED_ETAG_ENTRIES) {
    const oldest = cache.keys().next().value;
    if (oldest === undefined) break;
    cache.delete(oldest);
  }
}

let latestGlobalAgents: AgentsListResponse | null = null;
let hydratedAgentsScope: string | null = null;
let warmAgentsPromise: Promise<void> | null = null;
let warmAgentsController: AbortController | null = null;
let cacheGeneration = 0;

function browserSessionStorage(): SnapshotStorageLike | null {
  try {
    return typeof window !== "undefined" ? window.sessionStorage : null;
  } catch {
    return null;
  }
}

function sanitizeCarrierForCache(carrier: AgentCarrier): AgentCarrier {
  switch (carrier.kind) {
    case "herdr_terminal":
      return { kind: "herdr_terminal" };
    case "tmux_pane":
      return {
        kind: "tmux_pane",
        socket: null,
        pane_id: carrier.pane_id,
        target: null,
      };
    case "t3_thread":
      return {
        kind: "t3_thread",
        thread_id: carrier.thread_id,
        link: null,
      };
    case "bare_process":
      return {
        kind: "bare_process",
        start_id: null,
        entrypoint: carrier.entrypoint ?? null,
      };
    case "container_process":
      return {
        kind: "container_process",
        runtime: carrier.runtime,
        container: carrier.container,
      };
  }
}

function sanitizeControlModeForCache(mode: AgentControlMode): AgentControlMode {
  switch (mode.mode) {
    case "full_pty":
      return { mode: "full_pty" };
    case "observe_only":
      return { mode: "observe_only", reason: null };
    case "observe_with_ttyd":
      return { mode: "observe_with_ttyd", target_kind: mode.target_kind };
  }
}

/** Retain only first-paint safe fields when persisting `/api/agents` into
 * `sessionStorage` so unredacted `argv`, `labels`, `cwd`, `title`,
 * `session`, and `telemetry` secrets never remain in browser storage. */
export function sanitizeAgentsListForCache(data: AgentsListResponse): AgentsListResponse {
  const agents = data.agents.map((item) => ({
    address: item.address,
    machine: item.machine,
    name: item.name,
    origin:
      item.origin.kind === "spawn_managed"
        ? {
            kind: "spawn_managed" as const,
            owner_session: item.origin.owner_session,
            terminal_name: item.origin.terminal_name,
            workspace: null,
          }
        : { kind: "external" as const },
    carrier: sanitizeCarrierForCache(terminalCarrier(item)),
    control_mode: sanitizeControlModeForCache(terminalControlMode(item)),
    state: item.state,
    cwd: "",
    title: "",
    argv: [],
    labels: {},
    cols: item.cols,
    rows: item.rows,
    agent: item.agent,
    agent_status: item.agent_status,
    turn: item.turn,
    keep: item.keep,
  }));
  return { agents, count: agents.length };
}

function clearAgentRuntimeCaches(): void {
  cacheGeneration += 1;
  listEtagCache.clear();
  snapshotEtagCache.clear();
  eventsEtagCache.clear();
  queueListEtagCache.clear();
  queueItemEtagCache.clear();
  const storage = browserSessionStorage();
  const currentScope = tokenScope(getServeToken());
  removeSnapshot(storage, currentScope, "/api/agents");
  if (hydratedAgentsScope && hydratedAgentsScope !== currentScope) {
    removeSnapshot(storage, hydratedAgentsScope, "/api/agents");
  }
  latestGlobalAgents = null;
  hydratedAgentsScope = null;
  warmAgentsController?.abort();
  warmAgentsController = null;
  warmAgentsPromise = null;
}

subscribeAuthEpoch(() => clearAgentRuntimeCaches());
subscribeAuthSync(() => clearAgentRuntimeCaches());

const browserFetch: AgentFetch = (url, init) =>
  fetch(url, { credentials: "same-origin", ...init });

function epochGuards(requestEpoch: number, signal?: AbortSignal) {
  const requestGeneration = cacheGeneration;
  let selfUnauthorizedGeneration: number | null = null;
  const isCurrent = () =>
    !signal?.aborted &&
    getAuthEpoch() === requestEpoch &&
    cacheGeneration === requestGeneration;
  const onUnauthorized = () => {
    if (isCurrent()) {
      reportUnauthorizedStatus(401);
      selfUnauthorizedGeneration = cacheGeneration;
    }
  };
  return {
    isCurrent,
    onUnauthorized,
    requestGeneration,
    isSelfUnauthorized: () =>
      !signal?.aborted &&
      selfUnauthorizedGeneration !== null &&
      getAuthEpoch() === requestEpoch &&
      cacheGeneration === selfUnauthorizedGeneration,
  };
}

/** Synchronously return cached global agent list from memory or session storage.
 * Validates hydrated payloads strictly and evicts malformed entries + ETags. */
export function peekGlobalAgents(): AgentsListResponse | null {
  const scope = tokenScope(getServeToken());
  if (hydratedAgentsScope !== scope) {
    latestGlobalAgents = null;
    hydratedAgentsScope = scope;
    const storage = browserSessionStorage();
    const entries = loadSnapshots(storage, scope);
    const match = entries.find((entry) => entry.url === "/api/agents");
    if (match) {
      try {
        latestGlobalAgents = parseAgentsListResponse(match.raw);
      } catch {
        removeSnapshot(storage, scope, "/api/agents");
        listEtagCache.delete("/api/agents");
        latestGlobalAgents = null;
      }
    }
  }
  return latestGlobalAgents;
}

export function invalidateGlobalAgentQueueCache(address?: string): void {
  if (!address) {
    queueListEtagCache.clear();
    queueItemEtagCache.clear();
    return;
  }
  const prefix = `/api/agents/${encodeURIComponent(address)}/queue`;
  for (const key of Array.from(queueListEtagCache.keys())) {
    if (key === prefix || key.startsWith(`${prefix}?`)) {
      queueListEtagCache.delete(key);
    }
  }
  for (const key of Array.from(queueItemEtagCache.keys())) {
    if (key.startsWith(`${prefix}/`)) {
      queueItemEtagCache.delete(key);
    }
  }
}

export async function fetchGlobalAgents(
  includeAll: boolean,
  signal: AbortSignal,
): Promise<AgentResult<AgentsListResponse>> {
  const requestEpoch = getAuthEpoch();
  const requestScope = tokenScope(getServeToken());
  const { isCurrent, onUnauthorized, isSelfUnauthorized } = epochGuards(
    requestEpoch,
    signal,
  );
  if (!isCurrent()) {
    throw new DOMException("The operation was aborted.", "AbortError");
  }
  const startedAt = typeof performance !== "undefined" ? performance.now() : Date.now();
  recordReadStart();
  let settled = false;
  const settleCancel = () => {
    if (settled) return;
    settled = true;
    recordReadCancel();
  };
  const settleSuccess = (elapsedMs: number) => {
    if (settled) return;
    settled = true;
    recordReadSuccess(elapsedMs);
  };
  const settleFailure = (err: string) => {
    if (settled) return;
    settled = true;
    recordReadFailure(err);
  };
  try {
    const result = await fetchAgentsWithFetch(browserFetch, apiHeaders(), includeAll, {
      signal,
      etagCache: listEtagCache,
      onUnauthorized,
      isCurrent,
    });
    const elapsed =
      (typeof performance !== "undefined" ? performance.now() : Date.now()) - startedAt;
    if (!isCurrent() && !(isSelfUnauthorized() && !result.ok)) {
      settleCancel();
      throw new DOMException("The operation was aborted.", "AbortError");
    }
    if (result.ok) {
      settleSuccess(elapsed);
      if (!includeAll) {
        latestGlobalAgents = result.data;
        hydratedAgentsScope = requestScope;
        const etag = listEtagCache.get("/api/agents")?.etag ?? "live";
        saveSnapshot(
          browserSessionStorage(),
          requestScope,
          "/api/agents",
          etag,
          sanitizeAgentsListForCache(result.data),
        );
      }
    } else {
      settleFailure(result.error.kind);
    }
    return result;
  } catch (cause) {
    if (isAbortError(cause) || (!isCurrent() && !isSelfUnauthorized())) {
      settleCancel();
    } else {
      settleFailure(cause instanceof Error ? cause.message : String(cause));
    }
    throw cause;
  }
}

/** Pre-fetch global agent discovery into memory and redacted session storage. */
export function warmGlobalAgents(): Promise<void> {
  if (warmAgentsPromise) return warmAgentsPromise;
  const controller = new AbortController();
  warmAgentsController = controller;
  const timer =
    typeof window !== "undefined"
      ? window.setTimeout(() => controller.abort(), 10_000)
      : null;
  const run = fetchGlobalAgents(false, controller.signal)
    .then(
      () => undefined,
      () => undefined,
    )
    .finally(() => {
      if (timer !== null && typeof window !== "undefined") {
        window.clearTimeout(timer);
      }
      if (warmAgentsController === controller) {
        warmAgentsController = null;
        warmAgentsPromise = null;
      }
    });
  warmAgentsPromise = run;
  return run;
}

export function fetchGlobalAgentSnapshot(
  address: string,
  signal: AbortSignal,
  bypassEtag = false,
): Promise<AgentResult<TuiSnapshot>> {
  const { isCurrent, onUnauthorized } = epochGuards(getAuthEpoch(), signal);
  return fetchAgentSnapshotWithFetch(browserFetch, apiHeaders(), address, {
    signal,
    etagCache: snapshotEtagCache,
    bypassEtag,
    onUnauthorized,
    isCurrent,
  });
}

export function fetchGlobalAgentEvents(
  address: string,
  options: {
    limit?: number;
    afterKey?: string | null;
    bypassEtag?: boolean;
    signal: AbortSignal;
  },
): Promise<AgentResult<FusedEventsReport>> {
  const { isCurrent, onUnauthorized } = epochGuards(getAuthEpoch(), options.signal);
  if (validateTerminalAddress(address)) {
    try {
      const targetUrl = agentEventsUrl(address, {
        limit: options.limit,
        afterKey: options.afterKey,
      });
      const prefix = `/api/agents/${encodeURIComponent(address)}/events`;
      pruneBoundedUrlEtagCache(eventsEtagCache, targetUrl, prefix);
    } catch {
      // Let fetchAgentEventsWithFetch return a structured bad_request error.
    }
  }
  return fetchAgentEventsWithFetch(browserFetch, apiHeaders(), address, {
    limit: options.limit,
    afterKey: options.afterKey,
    bypassEtag: options.bypassEtag,
    signal: options.signal,
    etagCache: eventsEtagCache,
    onUnauthorized,
    isCurrent,
  });
}

export function postGlobalAgentAction(
  address: string,
  action: TuiAction,
  signal?: AbortSignal,
): Promise<AgentResult<TuiActionOutcome>> {
  const { onUnauthorized } = epochGuards(getAuthEpoch(), signal);
  return postAgentActionWithFetch(browserFetch, apiHeaders(), address, action, {
    signal,
    onUnauthorized,
  });
}

export function fetchGlobalAgentQueue(
  address: string,
  options: {
    all?: boolean;
    limit?: number;
    bypassEtag?: boolean;
    signal?: AbortSignal;
  } = {},
): Promise<AgentResult<AgentQueueList>> {
  const { isCurrent, onUnauthorized } = epochGuards(getAuthEpoch(), options.signal);
  if (validateTerminalAddress(address)) {
    try {
      const targetUrl = agentQueueListUrl(address, {
        all: options.all,
        limit: options.limit,
      });
      const prefix = `/api/agents/${encodeURIComponent(address)}/queue`;
      pruneBoundedUrlEtagCache(queueListEtagCache, targetUrl, prefix);
    } catch {
      // Let fetchAgentQueueListWithFetch return a structured bad_request error.
    }
  }
  return fetchAgentQueueListWithFetch(browserFetch, apiHeaders(), address, {
    all: options.all,
    limit: options.limit,
    bypassEtag: options.bypassEtag,
    signal: options.signal,
    etagCache: queueListEtagCache,
    onUnauthorized,
    isCurrent,
  });
}

async function invalidateQueueOnSuccess<T>(
  address: string,
  requestEpoch: number,
  requestGeneration: number,
  promise: Promise<AgentResult<T>>,
): Promise<AgentResult<T>> {
  const result = await promise;
  if (
    result.ok &&
    getAuthEpoch() === requestEpoch &&
    cacheGeneration === requestGeneration
  ) {
    invalidateGlobalAgentQueueCache(address);
  }
  return result;
}

export function postGlobalAgentQueueDispatch(
  address: string,
  request: AgentQueueDispatchRequest,
  signal?: AbortSignal,
): Promise<AgentResult<AgentQueueDispatchOutcome>> {
  const requestEpoch = getAuthEpoch();
  const { onUnauthorized, requestGeneration } = epochGuards(requestEpoch, signal);
  return invalidateQueueOnSuccess(
    address,
    requestEpoch,
    requestGeneration,
    postAgentQueueDispatchWithFetch(browserFetch, apiHeaders(), address, request, {
      signal,
      onUnauthorized,
    }),
  );
}

export function patchGlobalAgentQueueItem(
  address: string,
  id: number,
  text: string,
  signal?: AbortSignal,
): Promise<AgentResult<AgentQueueItem>> {
  const requestEpoch = getAuthEpoch();
  const { onUnauthorized, requestGeneration } = epochGuards(requestEpoch, signal);
  return invalidateQueueOnSuccess(
    address,
    requestEpoch,
    requestGeneration,
    patchAgentQueueItemWithFetch(browserFetch, apiHeaders(), address, id, text, {
      signal,
      onUnauthorized,
    }),
  );
}

export function deleteGlobalAgentQueueItem(
  address: string,
  id: number,
  signal?: AbortSignal,
): Promise<AgentResult<AgentQueueItem>> {
  const requestEpoch = getAuthEpoch();
  const { onUnauthorized, requestGeneration } = epochGuards(requestEpoch, signal);
  return invalidateQueueOnSuccess(
    address,
    requestEpoch,
    requestGeneration,
    deleteAgentQueueItemWithFetch(browserFetch, apiHeaders(), address, id, {
      signal,
      onUnauthorized,
    }),
  );
}

export function postGlobalAgentQueueReorder(
  address: string,
  id: number,
  beforeId: number | null,
  signal?: AbortSignal,
): Promise<AgentResult<AgentQueueReorderResult>> {
  const requestEpoch = getAuthEpoch();
  const { onUnauthorized, requestGeneration } = epochGuards(requestEpoch, signal);
  return invalidateQueueOnSuccess(
    address,
    requestEpoch,
    requestGeneration,
    postAgentQueueReorderWithFetch(browserFetch, apiHeaders(), address, id, beforeId, {
      signal,
      onUnauthorized,
    }),
  );
}

export function postGlobalAgentQueuePromote(
  address: string,
  id: number,
  request: AgentQueuePromoteRequest = {},
  signal?: AbortSignal,
): Promise<AgentResult<AgentQueueDispatchOutcome>> {
  const requestEpoch = getAuthEpoch();
  const { onUnauthorized, requestGeneration } = epochGuards(requestEpoch, signal);
  return invalidateQueueOnSuccess(
    address,
    requestEpoch,
    requestGeneration,
    postAgentQueuePromoteWithFetch(browserFetch, apiHeaders(), address, id, request, {
      signal,
      onUnauthorized,
    }),
  );
}

export function postGlobalAgentQueueRequeue(
  address: string,
  id: number,
  signal?: AbortSignal,
): Promise<AgentResult<AgentQueueItem>> {
  const requestEpoch = getAuthEpoch();
  const { onUnauthorized, requestGeneration } = epochGuards(requestEpoch, signal);
  return invalidateQueueOnSuccess(
    address,
    requestEpoch,
    requestGeneration,
    postAgentQueueRequeueWithFetch(browserFetch, apiHeaders(), address, id, {
      signal,
      onUnauthorized,
    }),
  );
}

export function postGlobalAgentQueueDrain(
  address: string,
  request: AgentQueueDrainRequest = {},
  signal?: AbortSignal,
): Promise<AgentResult<AgentQueueDrainOutcome>> {
  const requestEpoch = getAuthEpoch();
  const { onUnauthorized, requestGeneration } = epochGuards(requestEpoch, signal);
  return invalidateQueueOnSuccess(
    address,
    requestEpoch,
    requestGeneration,
    postAgentQueueDrainWithFetch(browserFetch, apiHeaders(), address, request, {
      signal,
      onUnauthorized,
    }),
  );
}

/**
 * Mint a one-shot observe (or owner interactive ttyd) WebSocket ticket for Issue #452 PR 2B (Track 2B).
 */
export async function postGlobalAgentAttachTicket(
  address: string,
  signal?: AbortSignal,
  mode: AttachMode = "observe",
): Promise<AttachTicketResponse> {
  if (!validateTerminalAddress(address)) {
    throw new AttachTicketHttpError(400, `invalid terminal address: ${address}`);
  }
  const requestEpoch = getAuthEpoch();
  const { isCurrent, onUnauthorized } = epochGuards(requestEpoch, signal);
  if (!isCurrent()) {
    throw new DOMException("The operation was aborted.", "AbortError");
  }
  const url = attachTicketPath(address, mode);
  const res = await browserFetch(url, {
    method: "POST",
    headers: apiHeaders(),
    signal,
  });
  if (!isCurrent()) {
    throw new DOMException("The operation was aborted.", "AbortError");
  }
  if (!res.ok) {
    let detail = "";
    try {
      const body = (await res.json()) as { error?: unknown; message?: unknown };
      if (typeof body?.error === "string") detail = body.error;
      else if (typeof body?.message === "string") detail = body.message;
    } catch {
      // Non-JSON error body: the status code alone drives classification.
    }
    if (!isCurrent()) {
      throw new DOMException("The operation was aborted.", "AbortError");
    }
    if (res.status === 401) {
      onUnauthorized();
    }
    throw new AttachTicketHttpError(
      res.status,
      detail
        ? `attach-ticket ${res.status}: ${detail}`
        : `attach-ticket request failed with status ${res.status}`,
    );
  }
  const body: unknown = await res.json();
  if (!isCurrent()) {
    throw new DOMException("The operation was aborted.", "AbortError");
  }
  const parsed = parseAttachTicketResponse(body, mode);
  if (parsed === null) {
    throw new AttachTicketHttpError(502, "attach-ticket response failed strict validation");
  }
  return parsed;
}
