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
import { recordReadCancel, recordReadFailure, recordReadStart, recordReadSuccess } from "./linkHealth.ts";
import { loadSnapshots, removeSnapshot, saveSnapshot, snapshotStorage, tokenScope } from "./snapshotCache.ts";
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
const ALL_ETAG_CACHES = [listEtagCache, snapshotEtagCache, eventsEtagCache, queueListEtagCache, queueItemEtagCache] as const;
const MAX_BOUNDED_ETAG_ENTRIES = 32;

function prunePrefix<T>(cache: Map<string, AgentEtagEntry<T>>, prefix: string, keepUrl?: string): void {
  for (const k of [...cache.keys()]) {
    if ((k === prefix || k.startsWith(`${prefix}?`)) && k !== keepUrl) cache.delete(k);
  }
}

function pruneBoundedEtagCache<T>(cache: Map<string, AgentEtagEntry<T>>, targetUrl: string, prefix?: string): void {
  if (prefix) prunePrefix(cache, prefix, targetUrl);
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
  for (const c of ALL_ETAG_CACHES) c.clear();
  const storage = snapshotStorage();
  const scope = tokenScope(getServeToken());
  removeSnapshot(storage, scope, "/api/agents");
  if (hydratedAgentsScope && hydratedAgentsScope !== scope) removeSnapshot(storage, hydratedAgentsScope, "/api/agents");
  latestGlobalAgents = null;
  hydratedAgentsScope = null;
  warmAgentsController?.abort();
  warmAgentsController = null;
  warmAgentsPromise = null;
}

subscribeAuthEpoch(clearAgentRuntimeCaches);
subscribeAuthSync(clearAgentRuntimeCaches);

const browserFetch: AgentFetch = (url, init) => fetch(url, { credentials: "same-origin", ...init });
const abortError = () => new DOMException("The operation was aborted.", "AbortError");

function epochGuards(requestEpoch: number, signal?: AbortSignal) {
  const requestGeneration = cacheGeneration;
  let selfUnauthorizedGen: number | null = null;
  const isCurrent = () =>
    !signal?.aborted && getAuthEpoch() === requestEpoch && cacheGeneration === requestGeneration;
  const onUnauthorized = () => {
    if (!isCurrent()) return;
    reportUnauthorizedStatus(401);
    selfUnauthorizedGen = cacheGeneration;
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
  prunePrefix(queueListEtagCache, prefix);
  for (const k of [...queueItemEtagCache.keys()]) {
    if (k.startsWith(`${prefix}/`)) queueItemEtagCache.delete(k);
  }
}

export async function fetchGlobalAgents(
  includeAll: boolean,
  signal: AbortSignal,
): Promise<AgentResult<AgentsListResponse>> {
  const requestEpoch = getAuthEpoch();
  const requestScope = tokenScope(getServeToken());
  const { isCurrent, onUnauthorized, isSelfUnauthorized } = epochGuards(requestEpoch, signal);
  if (!isCurrent()) throw abortError();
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
      throw abortError();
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
  const timer = typeof window !== "undefined" ? window.setTimeout(() => controller.abort(), 10_000) : null;
  const run = fetchGlobalAgents(false, controller.signal)
    .then(() => undefined, () => undefined)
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

function fetchBounded<T, O extends { signal?: AbortSignal }>(
  address: string,
  suffix: string,
  cache: Map<string, AgentEtagEntry<T>>,
  urlOf: (addr: string, opts: O) => string,
  run: (
    f: AgentFetch,
    h: Record<string, string>,
    addr: string,
    opts: O & { etagCache: Map<string, AgentEtagEntry<T>>; onUnauthorized: () => void; isCurrent: () => boolean },
  ) => Promise<AgentResult<T>>,
  options: O,
): Promise<AgentResult<T>> {
  const { isCurrent, onUnauthorized } = epochGuards(getAuthEpoch(), options.signal);
  if (validateTerminalAddress(address)) {
    try {
      pruneBoundedEtagCache(cache, urlOf(address, options), `/api/agents/${encodeURIComponent(address)}/${suffix}`);
    } catch {
      /* underlying fetch returns bad_request */
    }
  }
  return run(browserFetch, apiHeaders(), address, { ...options, etagCache: cache, onUnauthorized, isCurrent });
}

export const fetchGlobalAgentEvents = (
  address: string,
  options: { limit?: number; afterKey?: string | null; bypassEtag?: boolean; signal: AbortSignal },
): Promise<AgentResult<FusedEventsReport>> =>
  fetchBounded(address, "events", eventsEtagCache, agentEventsUrl, fetchAgentEventsWithFetch, options);

export const postGlobalAgentAction = (
  address: string,
  action: TuiAction,
  signal?: AbortSignal,
): Promise<AgentResult<TuiActionOutcome>> => {
  const { onUnauthorized } = epochGuards(getAuthEpoch(), signal);
  return postAgentActionWithFetch(browserFetch, apiHeaders(), address, action, { signal, onUnauthorized });
};

export const fetchGlobalAgentQueue = (
  address: string,
  options: { all?: boolean; limit?: number; bypassEtag?: boolean; signal?: AbortSignal } = {},
): Promise<AgentResult<AgentQueueList>> =>
  fetchBounded(address, "queue", queueListEtagCache, agentQueueListUrl, fetchAgentQueueListWithFetch, options);

type MutateOpts = { signal?: AbortSignal; onUnauthorized: () => void };

async function queueMutate<T>(
  address: string,
  signal: AbortSignal | undefined,
  run: (f: AgentFetch, h: Record<string, string>, opts: MutateOpts) => Promise<AgentResult<T>>,
): Promise<AgentResult<T>> {
  const requestEpoch = getAuthEpoch();
  const { onUnauthorized, requestGeneration } = epochGuards(requestEpoch, signal);
  const result = await run(browserFetch, apiHeaders(), { signal, onUnauthorized });
  if (result.ok && getAuthEpoch() === requestEpoch && cacheGeneration === requestGeneration) {
    invalidateGlobalAgentQueueCache(address);
  }
  return result;
}

export function postGlobalAgentQueueDispatch(
  address: string,
  request: AgentQueueDispatchRequest,
  signal?: AbortSignal,
  guards?: { readonly expectedPrincipal?: string | null; readonly expectedTargetSession?: string | null },
): Promise<AgentResult<AgentQueueDispatchOutcome>> {
  const extraHeaders: Record<string, string> = {};
  if (guards?.expectedPrincipal) extraHeaders["X-Spawn-Expected-Principal"] = guards.expectedPrincipal;
  if (guards?.expectedTargetSession) extraHeaders["X-Spawn-Expected-Target-Session"] = guards.expectedTargetSession;
  return queueMutate(address, signal, (f, h, opts) =>
    postAgentQueueDispatchWithFetch(f, h, address, request, {
      ...opts,
      ...(Object.keys(extraHeaders).length > 0 ? { extraHeaders } : {}),
    }),
  );
}

export const patchGlobalAgentQueueItem = (address: string, id: number, text: string, signal?: AbortSignal) =>
  queueMutate(address, signal, (f, h, o) => patchAgentQueueItemWithFetch(f, h, address, id, text, o));

export const deleteGlobalAgentQueueItem = (address: string, id: number, signal?: AbortSignal) =>
  queueMutate(address, signal, (f, h, o) => deleteAgentQueueItemWithFetch(f, h, address, id, o));

export const postGlobalAgentQueueReorder = (address: string, id: number, beforeId: number | null, signal?: AbortSignal) =>
  queueMutate(address, signal, (f, h, o) => postAgentQueueReorderWithFetch(f, h, address, id, beforeId, o));

export const postGlobalAgentQueuePromote = (
  address: string,
  id: number,
  request: AgentQueuePromoteRequest = {},
  signal?: AbortSignal,
) => queueMutate(address, signal, (f, h, o) => postAgentQueuePromoteWithFetch(f, h, address, id, request, o));

export const postGlobalAgentQueueRequeue = (address: string, id: number, signal?: AbortSignal) =>
  queueMutate(address, signal, (f, h, o) => postAgentQueueRequeueWithFetch(f, h, address, id, o));

export const postGlobalAgentQueueDrain = (
  address: string,
  request: AgentQueueDrainRequest = {},
  signal?: AbortSignal,
) => queueMutate(address, signal, (f, h, o) => postAgentQueueDrainWithFetch(f, h, address, request, o));

export async function postGlobalAgentAttachTicket(
  address: string,
  signal?: AbortSignal,
  mode: AttachMode = "observe",
): Promise<AttachTicketResponse> {
  if (!validateTerminalAddress(address)) {
    throw new AttachTicketHttpError(400, `invalid terminal address: ${address}`);
  }
  const { isCurrent, onUnauthorized } = epochGuards(getAuthEpoch(), signal);
  const check = () => {
    if (!isCurrent()) throw abortError();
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
      detail ? `attach-ticket ${res.status}: ${detail}` : `attach-ticket request failed with status ${res.status}`,
    );
  }
  const body: unknown = await res.json();
  check();
  const parsed = parseAttachTicketResponse(body);
  if (!parsed) throw new AttachTicketHttpError(502, "attach-ticket response failed strict validation");
  return parsed;
}
