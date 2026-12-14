// Browser HTTP client wrapper for global Agent Runtime endpoints.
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
  snapshotStorage,
  tokenScope,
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
  validateTerminalAddress,
  type AgentEtagEntry,
  type AgentFetch,
  type AgentQueueDispatchOutcome,
  type AgentQueueDispatchRequest,
  type AgentQueueDrainRequest,
  type AgentQueueItem,
  type AgentQueueList,
  type AgentQueuePromoteRequest,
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
    for (const k of Array.from(cache.keys())) {
      if ((k === replacePrefix || k.startsWith(`${replacePrefix}?`)) && k !== targetUrl)
        cache.delete(k);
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

/** Strip sensitive fields before persisting `/api/agents` in browser storage. */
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
  const storage = snapshotStorage(),
    scope = tokenScope(getServeToken());
  removeSnapshot(storage, scope, "/api/agents");
  if (hydratedAgentsScope && hydratedAgentsScope !== scope)
    removeSnapshot(storage, hydratedAgentsScope, "/api/agents");
  latestGlobalAgents = null;
  hydratedAgentsScope = null;
  warmAgentsController?.abort();
  warmAgentsController = null;
  warmAgentsPromise = null;
}

subscribeAuthEpoch(clearAgentRuntimeCaches);
subscribeAuthSync(clearAgentRuntimeCaches);

const browserFetch: AgentFetch = (url, init) => fetch(url, { credentials: "same-origin", ...init });

function epochGuards(requestEpoch: number, signal?: AbortSignal) {
  const requestGeneration = cacheGeneration;
  let selfUnauthorizedGen: number | null = null;
  const isCurrent = () =>
    !signal?.aborted && getAuthEpoch() === requestEpoch && cacheGeneration === requestGeneration;
  const onUnauthorized = () => {
    if (isCurrent()) {
      reportUnauthorizedStatus(401);
      selfUnauthorizedGen = cacheGeneration;
    }
  };
  return {
    isCurrent,
    onUnauthorized,
    requestGeneration,
    isSelfUnauthorized: () =>
      !signal?.aborted &&
      selfUnauthorizedGen !== null &&
      getAuthEpoch() === requestEpoch &&
      cacheGeneration === selfUnauthorizedGen,
  };
}

export function peekGlobalAgents(): AgentsListResponse | null {
  const scope = tokenScope(getServeToken());
  if (hydratedAgentsScope !== scope) {
    latestGlobalAgents = null;
    hydratedAgentsScope = scope;
    const storage = snapshotStorage();
    const match = loadSnapshots(storage, scope).find((e) => e.url === "/api/agents");
    if (match) {
      try {
        latestGlobalAgents = parseAgentsListResponse(match.raw);
      } catch {
        removeSnapshot(storage, scope, "/api/agents");
        listEtagCache.delete("/api/agents");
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
  for (const k of Array.from(queueListEtagCache.keys()))
    if (k === prefix || k.startsWith(`${prefix}?`)) queueListEtagCache.delete(k);
  for (const k of Array.from(queueItemEtagCache.keys()))
    if (k.startsWith(`${prefix}/`)) queueItemEtagCache.delete(k);
}

export async function fetchGlobalAgents(
  includeAll: boolean,
  signal: AbortSignal,
): Promise<AgentResult<AgentsListResponse>> {
  const requestEpoch = getAuthEpoch(),
    requestScope = tokenScope(getServeToken());
  const { isCurrent, onUnauthorized, isSelfUnauthorized } = epochGuards(requestEpoch, signal);
  if (!isCurrent()) throw new DOMException("The operation was aborted.", "AbortError");
  const now = () => (typeof performance !== "undefined" ? performance.now() : Date.now());
  const startedAt = now();
  recordReadStart();
  let settled = false;
  const settle = (fn: () => void) => {
    if (!settled) {
      settled = true;
      fn();
    }
  };
  try {
    const result = await fetchAgentsWithFetch(browserFetch, apiHeaders(), includeAll, {
      signal,
      etagCache: listEtagCache,
      onUnauthorized,
      isCurrent,
    });
    const elapsed = now() - startedAt;
    if (!isCurrent() && !(isSelfUnauthorized() && !result.ok)) {
      settle(recordReadCancel);
      throw new DOMException("The operation was aborted.", "AbortError");
    }
    if (result.ok) {
      settle(() => recordReadSuccess(elapsed));
      if (!includeAll) {
        latestGlobalAgents = result.data;
        hydratedAgentsScope = requestScope;
        saveSnapshot(
          snapshotStorage(),
          requestScope,
          "/api/agents",
          listEtagCache.get("/api/agents")?.etag ?? "live",
          sanitizeAgentsListForCache(result.data),
        );
      }
    } else {
      settle(() => recordReadFailure(result.error.kind));
    }
    return result;
  } catch (cause) {
    settle(
      isAbortError(cause) || (!isCurrent() && !isSelfUnauthorized())
        ? recordReadCancel
        : () => recordReadFailure(cause instanceof Error ? cause.message : String(cause)),
    );
    throw cause;
  }
}

export function warmGlobalAgents(): Promise<void> {
  if (warmAgentsPromise) return warmAgentsPromise;
  const controller = new AbortController();
  warmAgentsController = controller;
  const timer =
    typeof window !== "undefined" ? window.setTimeout(() => controller.abort(), 10_000) : null;
  const run = fetchGlobalAgents(false, controller.signal)
    .then(
      () => undefined,
      () => undefined,
    )
    .finally(() => {
      if (timer !== null && typeof window !== "undefined") window.clearTimeout(timer);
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
  options: { limit?: number; afterKey?: string | null; bypassEtag?: boolean; signal: AbortSignal },
): Promise<AgentResult<FusedEventsReport>> {
  const { isCurrent, onUnauthorized } = epochGuards(getAuthEpoch(), options.signal);
  if (validateTerminalAddress(address)) {
    try {
      pruneBoundedUrlEtagCache(
        eventsEtagCache,
        agentEventsUrl(address, options),
        `/api/agents/${encodeURIComponent(address)}/events`,
      );
    } catch {
      /* let fetchAgentEventsWithFetch return bad_request */
    }
  }
  return fetchAgentEventsWithFetch(browserFetch, apiHeaders(), address, {
    ...options,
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
  options: { all?: boolean; limit?: number; bypassEtag?: boolean; signal?: AbortSignal } = {},
): Promise<AgentResult<AgentQueueList>> {
  const { isCurrent, onUnauthorized } = epochGuards(getAuthEpoch(), options.signal);
  if (validateTerminalAddress(address)) {
    try {
      pruneBoundedUrlEtagCache(
        queueListEtagCache,
        agentQueueListUrl(address, options),
        `/api/agents/${encodeURIComponent(address)}/queue`,
      );
    } catch {
      /* let fetchAgentQueueListWithFetch return bad_request */
    }
  }
  return fetchAgentQueueListWithFetch(browserFetch, apiHeaders(), address, {
    ...options,
    etagCache: queueListEtagCache,
    onUnauthorized,
    isCurrent,
  });
}

async function queueMutate<T>(
  address: string,
  signal: AbortSignal | undefined,
  run: (opts: { signal?: AbortSignal; onUnauthorized: () => void }) => Promise<AgentResult<T>>,
): Promise<AgentResult<T>> {
  const requestEpoch = getAuthEpoch();
  const { onUnauthorized, requestGeneration } = epochGuards(requestEpoch, signal);
  const result = await run({ signal, onUnauthorized });
  if (result.ok && getAuthEpoch() === requestEpoch && cacheGeneration === requestGeneration) {
    invalidateGlobalAgentQueueCache(address);
  }
  return result;
}

export function postGlobalAgentQueueDispatch(
  address: string,
  request: AgentQueueDispatchRequest,
  signal?: AbortSignal,
  guards?: {
    readonly expectedPrincipal?: string | null;
    readonly expectedTargetSession?: string | null;
  },
): Promise<AgentResult<AgentQueueDispatchOutcome>> {
  const extraHeaders: Record<string, string> = {};
  if (guards?.expectedPrincipal)
    extraHeaders["X-Spawn-Expected-Principal"] = guards.expectedPrincipal;
  if (guards?.expectedTargetSession)
    extraHeaders["X-Spawn-Expected-Target-Session"] = guards.expectedTargetSession;
  return queueMutate(address, signal, (opts) =>
    postAgentQueueDispatchWithFetch(browserFetch, apiHeaders(), address, request, {
      ...opts,
      ...(Object.keys(extraHeaders).length > 0 ? { extraHeaders } : {}),
    }),
  );
}

export const patchGlobalAgentQueueItem = (
  address: string,
  id: number,
  text: string,
  signal?: AbortSignal,
) =>
  queueMutate(address, signal, (opts) =>
    patchAgentQueueItemWithFetch(browserFetch, apiHeaders(), address, id, text, opts),
  );

export const deleteGlobalAgentQueueItem = (address: string, id: number, signal?: AbortSignal) =>
  queueMutate(address, signal, (opts) =>
    deleteAgentQueueItemWithFetch(browserFetch, apiHeaders(), address, id, opts),
  );

export const postGlobalAgentQueueReorder = (
  address: string,
  id: number,
  beforeId: number | null,
  signal?: AbortSignal,
) =>
  queueMutate(address, signal, (opts) =>
    postAgentQueueReorderWithFetch(browserFetch, apiHeaders(), address, id, beforeId, opts),
  );

export const postGlobalAgentQueuePromote = (
  address: string,
  id: number,
  request: AgentQueuePromoteRequest = {},
  signal?: AbortSignal,
) =>
  queueMutate(address, signal, (opts) =>
    postAgentQueuePromoteWithFetch(browserFetch, apiHeaders(), address, id, request, opts),
  );

export const postGlobalAgentQueueRequeue = (address: string, id: number, signal?: AbortSignal) =>
  queueMutate(address, signal, (opts) =>
    postAgentQueueRequeueWithFetch(browserFetch, apiHeaders(), address, id, opts),
  );

export const postGlobalAgentQueueDrain = (
  address: string,
  request: AgentQueueDrainRequest = {},
  signal?: AbortSignal,
) =>
  queueMutate(address, signal, (opts) =>
    postAgentQueueDrainWithFetch(browserFetch, apiHeaders(), address, request, opts),
  );

export async function postGlobalAgentAttachTicket(
  address: string,
  signal?: AbortSignal,
  mode: AttachMode = "observe",
): Promise<AttachTicketResponse> {
  if (!validateTerminalAddress(address))
    throw new AttachTicketHttpError(400, `invalid terminal address: ${address}`);
  const { isCurrent, onUnauthorized } = epochGuards(getAuthEpoch(), signal);
  const check = () => {
    if (!isCurrent()) throw new DOMException("The operation was aborted.", "AbortError");
  };
  check();
  const headers = apiHeaders();
  const init: RequestInit = { method: "POST", headers, signal };
  if (mode === "interactive") {
    headers["Content-Type"] = "application/json";
    init.body = JSON.stringify({ mode });
  }
  const res = await browserFetch(attachTicketPath(address), init);
  check();
  if (!res.ok) {
    let detail = "";
    try {
      const b = (await res.json()) as { error?: unknown; message?: unknown };
      if (typeof b?.error === "string") detail = b.error;
      else if (typeof b?.message === "string") detail = b.message;
    } catch {
      /* status-only fallback */
    }
    check();
    if (res.status === 401) onUnauthorized();
    throw new AttachTicketHttpError(
      res.status,
      detail
        ? `attach-ticket ${res.status}: ${detail}`
        : `attach-ticket request failed with status ${res.status}`,
    );
  }
  const body: unknown = await res.json();
  check();
  const parsed = parseAttachTicketResponse(body);
  if (!parsed)
    throw new AttachTicketHttpError(502, "attach-ticket response failed strict validation");
  return parsed;
}
