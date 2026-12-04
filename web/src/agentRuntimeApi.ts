// Browser HTTP client wrapper for global Agent Runtime endpoints (Wave-AR AR-3 / AR-4A / AR-4C).
// Connects pure fetch helpers in `./agentRuntime.ts` with the dashboard's
// shared Bearer token headers, ETag cache, and 401 auth gate signaling.

import {
  AttachTicketHttpError,
  attachTicketPath,
  parseAttachTicketResponse,
  type AttachTicketResponse,
} from "./agentAttach.ts";
import { apiHeaders, getServeToken, reportUnauthorizedStatus, subscribeAuthSync } from "./api.ts";
import {
  recordReadCancel,
  recordReadFailure,
  recordReadStart,
  recordReadSuccess,
} from "./linkHealth.ts";
import {
  loadSnapshots,
  saveSnapshot,
  tokenScope,
  type SnapshotStorageLike,
} from "./snapshotCache.ts";
import {
  agentEventsUrl,
  agentQueueListUrl,
  deleteAgentQueueItemWithFetch,
  fetchAgentsWithFetch,
  fetchAgentEventsWithFetch,
  fetchAgentQueueListWithFetch,
  fetchAgentSnapshotWithFetch,
  patchAgentQueueItemWithFetch,
  postAgentActionWithFetch,
  postAgentQueueDispatchWithFetch,
  postAgentQueueDrainWithFetch,
  postAgentQueuePromoteWithFetch,
  postAgentQueueReorderWithFetch,
  postAgentQueueRequeueWithFetch,
  validateTerminalAddress,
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

function browserSessionStorage(): SnapshotStorageLike | null {
  try {
    return typeof window !== "undefined" ? window.sessionStorage : null;
  } catch {
    return null;
  }
}

function isAgentsListPayload(raw: unknown): raw is AgentsListResponse {
  if (raw === null || typeof raw !== "object") return false;
  const candidate = raw as { agents?: unknown; count?: unknown };
  return Array.isArray(candidate.agents) && typeof candidate.count === "number";
}

subscribeAuthSync(() => {
  listEtagCache.clear();
  snapshotEtagCache.clear();
  eventsEtagCache.clear();
  queueListEtagCache.clear();
  queueItemEtagCache.clear();
  latestGlobalAgents = null;
  hydratedAgentsScope = null;
  warmAgentsPromise = null;
});

const browserFetch: AgentFetch = (url, init) =>
  fetch(url, { credentials: "same-origin", ...init });
const onUnauthorized = () => reportUnauthorizedStatus(401);

/** Synchronously return cached global agent list from memory or session storage. */
export function peekGlobalAgents(): AgentsListResponse | null {
  const scope = tokenScope(getServeToken());
  if (hydratedAgentsScope !== scope) {
    latestGlobalAgents = null;
    hydratedAgentsScope = scope;
    const entries = loadSnapshots(browserSessionStorage(), scope);
    const match = entries.find((entry) => entry.url === "/api/agents");
    if (match && isAgentsListPayload(match.raw)) {
      latestGlobalAgents = match.raw;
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
  const startedAt = typeof performance !== "undefined" ? performance.now() : Date.now();
  recordReadStart();
  try {
    const result = await fetchAgentsWithFetch(browserFetch, apiHeaders(), includeAll, {
      signal,
      etagCache: listEtagCache,
      onUnauthorized,
    });
    const elapsed =
      (typeof performance !== "undefined" ? performance.now() : Date.now()) - startedAt;
    if (signal.aborted) {
      recordReadCancel();
      return result;
    }
    if (result.ok) {
      recordReadSuccess(elapsed);
      if (!includeAll) {
        const scope = tokenScope(getServeToken());
        latestGlobalAgents = result.data;
        hydratedAgentsScope = scope;
        const etag = listEtagCache.get("/api/agents")?.etag ?? "live";
        saveSnapshot(browserSessionStorage(), scope, "/api/agents", etag, result.data);
      }
    } else {
      recordReadFailure(result.error.message || result.error.kind);
    }
    return result;
  } catch (cause) {
    if (signal.aborted || (cause instanceof Error && cause.name === "AbortError")) {
      recordReadCancel();
    } else {
      recordReadFailure(cause instanceof Error ? cause.message : String(cause));
    }
    throw cause;
  }
}

/** Pre-fetch global agent discovery into memory and session storage. */
export function warmGlobalAgents(): Promise<void> {
  if (warmAgentsPromise) return warmAgentsPromise;
  const controller = new AbortController();
  const timer =
    typeof window !== "undefined"
      ? window.setTimeout(() => controller.abort(), 10_000)
      : null;
  warmAgentsPromise = fetchGlobalAgents(false, controller.signal)
    .then(
      () => undefined,
      () => undefined,
    )
    .finally(() => {
      if (timer !== null && typeof window !== "undefined") {
        window.clearTimeout(timer);
      }
      warmAgentsPromise = null;
    });
  return warmAgentsPromise;
}

export function fetchGlobalAgentSnapshot(
  address: string,
  signal: AbortSignal,
  bypassEtag = false,
): Promise<AgentResult<TuiSnapshot>> {
  return fetchAgentSnapshotWithFetch(browserFetch, apiHeaders(), address, {
    signal,
    etagCache: snapshotEtagCache,
    bypassEtag,
    onUnauthorized,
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
  });
}

export function postGlobalAgentAction(
  address: string,
  action: TuiAction,
  signal?: AbortSignal,
): Promise<AgentResult<TuiActionOutcome>> {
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
  });
}

async function invalidateQueueOnSuccess<T>(
  address: string,
  promise: Promise<AgentResult<T>>,
): Promise<AgentResult<T>> {
  const result = await promise;
  if (result.ok) {
    invalidateGlobalAgentQueueCache(address);
  }
  return result;
}

export function postGlobalAgentQueueDispatch(
  address: string,
  request: AgentQueueDispatchRequest,
  signal?: AbortSignal,
): Promise<AgentResult<AgentQueueDispatchOutcome>> {
  return invalidateQueueOnSuccess(
    address,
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
  return invalidateQueueOnSuccess(
    address,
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
  return invalidateQueueOnSuccess(
    address,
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
  return invalidateQueueOnSuccess(
    address,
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
  return invalidateQueueOnSuccess(
    address,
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
  return invalidateQueueOnSuccess(
    address,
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
  return invalidateQueueOnSuccess(
    address,
    postAgentQueueDrainWithFetch(browserFetch, apiHeaders(), address, request, {
      signal,
      onUnauthorized,
    }),
  );
}

/**
 * Mint a one-shot observe WebSocket ticket for Issue #452 PR 2B (Track 2B).
 * The attach state machine needs the precise HTTP status for its
 * classification table (401 -> global auth gate + no retry; 403 -> forbidden;
 * 404 -> manual retry; 429/5xx -> bounded auto-reconnect), so unlike the
 * structured `AgentResult` wrappers this throws `AttachTicketHttpError` on
 * every non-OK response instead of returning a result envelope.
 */
export async function postGlobalAgentAttachTicket(
  address: string,
  signal?: AbortSignal,
): Promise<AttachTicketResponse> {
  if (!validateTerminalAddress(address)) {
    throw new AttachTicketHttpError(400, `invalid terminal address: ${address}`);
  }
  const url = attachTicketPath(address);
  const res = await browserFetch(url, {
    method: "POST",
    headers: apiHeaders(),
    signal,
  });
  if (res.status === 401) {
    onUnauthorized();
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
    throw new AttachTicketHttpError(
      res.status,
      detail
        ? `attach-ticket ${res.status}: ${detail}`
        : `attach-ticket request failed with status ${res.status}`,
    );
  }
  const body: unknown = await res.json();
  // P2-1: one shared strict parser for the wire contract (discriminator
  // protocol/mode, exact subprotocol, non-empty token grammar, positive
  // TTL). A 200 with a drifted body is a 502-class protocol failure rather
  // than a socket opened on an unverified ticket shape.
  const parsed = parseAttachTicketResponse(body);
  if (parsed === null) {
    throw new AttachTicketHttpError(502, "attach-ticket response failed strict validation");
  }
  return parsed;
}
