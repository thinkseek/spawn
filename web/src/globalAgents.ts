import {
  apiHeaders,
  getAuthEpoch,
  getServeToken,
  reportUnauthorizedStatus,
  subscribeAuthEpoch,
  subscribeAuthSync,
} from "./api.ts";
import { fetchAgentsWithFetch } from "./agent-runtime/http.ts";
import { parseAgentsListResponse, parseControlLease, type AgentControlLease } from "./agent-runtime/validators.ts";
export type { AgentControlLease };
import type {
  AgentEtagEntry,
  AgentFetch,
  AgentResult,
  AgentsListResponse,
  T3RespondAnswerValue,
} from "./agent-runtime/types.ts";
import { recordReadCancel, recordReadFailure, recordReadStart, recordReadSuccess } from "./linkHealth.ts";
import { loadSnapshots, removeSnapshot, saveSnapshot, snapshotStorage, tokenScope } from "./snapshotCache.ts";
import { isAbortError } from "./token.ts";

const listEtagCache = new Map<string, AgentEtagEntry<AgentsListResponse>>();
const WARM_FRESH_MS = 1_500;
let latestGlobalAgents: AgentsListResponse | null = null;
let hydratedAgentsScope: string | null = null;
let warmAgentsPromise: Promise<void> | null = null;
let warmAgentsController: AbortController | null = null;
let warmAgentsInflight: {
  epoch: number;
  generation: number;
  promise: Promise<AgentResult<AgentsListResponse>>;
} | null = null;
let warmAgentsFreshUntilMs = 0;
let cacheGeneration = 0;
let networkRequestSeq = 0;
let latestAgentsWriteSeq = 0;

/** Strip sensitive fields before persisting `/api/agents` in browser storage. */
export function sanitizeAgentsListForCache(data: AgentsListResponse): AgentsListResponse {
  const agents = data.agents.map((item) => {
    const labels: Record<string, string> = {};
    if (item.labels["spawn.carrier"]) labels["spawn.carrier"] = item.labels["spawn.carrier"];
    if (item.labels["spawn.source"]) labels["spawn.source"] = item.labels["spawn.source"];
    if (item.labels["spawn.capabilities"]) labels["spawn.capabilities"] = item.labels["spawn.capabilities"];
    if (item.labels["spawn.capability.multi_select_answers"]) {
      labels["spawn.capability.multi_select_answers"] = item.labels["spawn.capability.multi_select_answers"];
    }
    return {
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
      labels,
      cols: item.cols,
      rows: item.rows,
      agent: item.agent,
      agent_status: item.agent_status,
      ...(item.agent_phase ? { agent_phase: item.agent_phase } : {}),
      turn: item.turn,
      keep: item.keep,
    };
  });
  return { agents, count: agents.length };
}

function clearGlobalAgentsCache(): void {
  cacheGeneration += 1;
  listEtagCache.clear();
  const storage = snapshotStorage();
  const scope = tokenScope(getServeToken());
  removeSnapshot(storage, scope, "/api/agents");
  if (hydratedAgentsScope && hydratedAgentsScope !== scope)
    removeSnapshot(storage, hydratedAgentsScope, "/api/agents");
  latestGlobalAgents = null;
  hydratedAgentsScope = null;
  warmAgentsController?.abort();
  warmAgentsController = null;
  warmAgentsPromise = null;
  warmAgentsInflight = null;
  warmAgentsFreshUntilMs = 0;
  networkRequestSeq = 0;
  latestAgentsWriteSeq = 0;
}

subscribeAuthEpoch(clearGlobalAgentsCache);
subscribeAuthSync(clearGlobalAgentsCache);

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

function awaitWithSignal<T>(promise: Promise<T>, signal: AbortSignal): Promise<T> {
  if (signal.aborted) return Promise.reject(abortError());
  return new Promise<T>((resolve, reject) => {
    const onAbort = () => reject(abortError());
    signal.addEventListener("abort", onAbort, { once: true });
    promise.then(
      (value) => {
        signal.removeEventListener("abort", onAbort);
        resolve(value);
      },
      (err) => {
        signal.removeEventListener("abort", onAbort);
        reject(err);
      },
    );
  });
}

async function fetchGlobalAgentsNetwork(
  includeAll: boolean,
  signal: AbortSignal,
): Promise<AgentResult<AgentsListResponse>> {
  const requestEpoch = getAuthEpoch();
  const requestScope = tokenScope(getServeToken());
  const requestSeq = includeAll ? 0 : ++networkRequestSeq;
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
      if (!includeAll && requestSeq > latestAgentsWriteSeq) {
        latestAgentsWriteSeq = requestSeq;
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

export async function fetchGlobalAgents(
  includeAll: boolean,
  signal: AbortSignal,
): Promise<AgentResult<AgentsListResponse>> {
  if (!includeAll) {
    const requestEpoch = getAuthEpoch();
    const requestGeneration = cacheGeneration;
    const requestScope = tokenScope(getServeToken());
    if (signal.aborted) throw abortError();
    if (
      latestGlobalAgents !== null &&
      hydratedAgentsScope === requestScope &&
      warmAgentsFreshUntilMs > Date.now()
    ) {
      warmAgentsFreshUntilMs = 0;
      return { ok: true, data: latestGlobalAgents };
    }
    if (
      warmAgentsInflight &&
      warmAgentsInflight.epoch === requestEpoch &&
      warmAgentsInflight.generation === requestGeneration
    ) {
      const result = await awaitWithSignal(warmAgentsInflight.promise, signal);
      if (getAuthEpoch() !== requestEpoch || cacheGeneration !== requestGeneration) throw abortError();
      warmAgentsFreshUntilMs = 0;
      return result;
    }
  }
  return fetchGlobalAgentsNetwork(includeAll, signal);
}

export function warmGlobalAgents(): Promise<void> {
  if (warmAgentsPromise) return warmAgentsPromise;
  const controller = new AbortController();
  const epoch = getAuthEpoch();
  const generation = cacheGeneration;
  warmAgentsController = controller;
  const timer = typeof window !== "undefined" ? window.setTimeout(() => controller.abort(), 10_000) : null;
  const req = fetchGlobalAgentsNetwork(false, controller.signal);
  warmAgentsInflight = { epoch, generation, promise: req };
  const run = req
    .then(
      (res) => {
        if (res.ok && getAuthEpoch() === epoch && cacheGeneration === generation) {
          warmAgentsFreshUntilMs = Date.now() + WARM_FRESH_MS;
        }
      },
      () => undefined,
    )
    .finally(() => {
      if (timer !== null && typeof window !== "undefined") window.clearTimeout(timer);
      if (warmAgentsInflight?.promise === req) warmAgentsInflight = null;
      if (warmAgentsController === controller) {
        warmAgentsController = null;
        warmAgentsPromise = null;
      }
    });
  warmAgentsPromise = run;
  return run;
}

export interface NodeGuardianEnsureResponse {
  node: string;
  address: string;
  status: string;
  agent_id: string;
  session_id: string;
  engine?: string | null;
  model?: string | null;
  fallback?: boolean;
  fallback_reason?: string | null;
}

const SAFE_NODE_NAME_RE = /^[A-Za-z0-9][A-Za-z0-9._-]{0,127}$/;

export async function postNodeGuardianEnsure(
  nodeName: string,
  signal?: AbortSignal,
): Promise<AgentResult<NodeGuardianEnsureResponse>> {
  const trimmed = nodeName.trim();
  if (!SAFE_NODE_NAME_RE.test(trimmed) || trimmed.includes("..")) {
    return { ok: false, error: { kind: "bad_request", message: `invalid node name: ${nodeName}` } };
  }
  const { isCurrent, onUnauthorized } = epochGuards(getAuthEpoch(), signal);
  if (!isCurrent()) throw abortError();
  const headers = { ...apiHeaders(), "Content-Type": "application/json" };
  let res: Awaited<ReturnType<typeof browserFetch>>;
  try {
    res = await browserFetch(`/api/nodes/${encodeURIComponent(trimmed)}/guardian/ensure`, {
      method: "POST",
      headers,
      body: "{}",
      signal,
    });
  } catch (cause) {
    if (isAbortError(cause)) throw cause;
    return {
      ok: false,
      error: { kind: "network", message: cause instanceof Error ? cause.message : String(cause) },
    };
  }
  if (!isCurrent()) throw abortError();
  let body: unknown = null;
  try {
    body = await res.json();
  } catch {
    body = null;
  }
  const errMsg =
    body && typeof body === "object" && typeof (body as { error?: unknown }).error === "string"
      ? String((body as { error: string }).error)
      : `HTTP ${res.status}`;
  if (!res.ok) {
    if (res.status === 401) {
      onUnauthorized();
      return { ok: false, error: { kind: "unauthorized", message: errMsg } };
    }
    if (res.status === 403) return { ok: false, error: { kind: "forbidden_readonly", message: errMsg } };
    if (res.status === 400) return { ok: false, error: { kind: "bad_request", message: errMsg } };
    if (res.status === 404) return { ok: false, error: { kind: "not_found", message: errMsg } };
    return { ok: false, error: { kind: "unavailable", message: errMsg } };
  }
  if (
    !body ||
    typeof body !== "object" ||
    typeof (body as Record<string, unknown>).address !== "string" ||
    typeof (body as Record<string, unknown>).node !== "string"
  ) {
    return { ok: false, error: { kind: "unavailable", message: "invalid guardian ensure payload" } };
  }
  const rec = body as Record<string, unknown>;
  warmAgentsFreshUntilMs = 0;
  return {
    ok: true,
    data: {
      node: String(rec.node),
      address: String(rec.address),
      status: typeof rec.status === "string" ? rec.status : "running",
      agent_id: typeof rec.agent_id === "string" ? rec.agent_id : `agent_guardian_${trimmed}`,
      session_id: typeof rec.session_id === "string" ? rec.session_id : `session_guardian_${trimmed}`,
      engine: typeof rec.engine === "string" ? rec.engine : null,
      model: typeof rec.model === "string" ? rec.model : null,
      fallback: rec.fallback === true,
      fallback_reason: typeof rec.fallback_reason === "string" ? rec.fallback_reason : null,
    },
  };
}

interface AgentActionResponse {
  ok: boolean;
  status?: string;
  outcome?: string;
}

async function postAgentJson(
  url: string,
  payload: Record<string, unknown>,
  signal?: AbortSignal,
): Promise<AgentResult<unknown>> {
  const { isCurrent, onUnauthorized } = epochGuards(getAuthEpoch(), signal);
  if (!isCurrent()) throw abortError();
  let res: Awaited<ReturnType<typeof browserFetch>>;
  try {
    res = await browserFetch(url, {
      method: "POST",
      headers: { ...apiHeaders(), "Content-Type": "application/json" },
      body: JSON.stringify(payload),
      signal,
    });
  } catch (cause) {
    if (isAbortError(cause)) throw cause;
    return { ok: false, error: { kind: "network", message: cause instanceof Error ? cause.message : String(cause) } };
  }
  if (!isCurrent()) throw abortError();
  const body = await res.json().catch(() => null);
  const errMsg = body && typeof body === "object" && typeof (body as { error?: unknown }).error === "string"
    ? String((body as { error: string }).error)
    : `HTTP ${res.status}`;
  if (!res.ok) {
    if (res.status === 401) { onUnauthorized(); return { ok: false, error: { kind: "unauthorized", message: errMsg } }; }
    if (res.status === 403) return { ok: false, error: { kind: "forbidden_readonly", message: errMsg } };
    if (res.status === 400) return { ok: false, error: { kind: "bad_request", message: errMsg } };
    if (res.status === 404) return { ok: false, error: { kind: "not_found", message: errMsg } };
    if (res.status === 409) return { ok: false, error: { kind: "state_conflict", message: errMsg } };
    return { ok: false, error: { kind: "unavailable", message: errMsg } };
  }
  warmAgentsFreshUntilMs = 0;
  return { ok: true, data: body };
}

async function postAgentAction(
  address: string,
  payload: Record<string, unknown>,
  signal?: AbortSignal,
): Promise<AgentResult<AgentActionResponse>> {
  const trimmed = address.trim();
  if (!trimmed) return { ok: false, error: { kind: "bad_request", message: "empty terminal address" } };
  const res = await postAgentJson(`/api/agents/${encodeURIComponent(trimmed)}/action`, payload, signal);
  if (!res.ok) return res;
  const rec = res.data && typeof res.data === "object" ? (res.data as Record<string, unknown>) : {};
  return {
    ok: true,
    data: {
      ok: true,
      status: typeof rec.status === "string" ? rec.status : undefined,
      outcome: typeof rec.outcome === "string" ? rec.outcome : undefined,
    },
  };
}

export function postAgentSendText(
  address: string,
  text: string,
  signal?: AbortSignal,
): Promise<AgentResult<AgentActionResponse>> {
  return postAgentAction(address, { action: "send_text", text }, signal);
}

export function postAgentInterrupt(
  address: string,
  signal?: AbortSignal,
): Promise<AgentResult<AgentActionResponse>> {
  return postAgentAction(address, { action: "interrupt" }, signal);
}

export function postAgentRespondRequest(
  address: string,
  req: {
    request_id: string;
    decision?: string;
    feedback?: string;
    answers?: Record<string, T3RespondAnswerValue>;
  },
  signal?: AbortSignal,
): Promise<AgentResult<AgentActionResponse>> {
  const payload: Record<string, unknown> = {
    action: "respond_request",
    request_id: req.request_id,
  };
  if (req.decision) payload.decision = req.decision;
  if (req.feedback) payload.feedback = req.feedback;
  if (req.answers && Object.keys(req.answers).length > 0) payload.answers = req.answers;
  return postAgentAction(address, payload, signal);
}

export async function postAgentLease(
  address: string,
  action: "acquire" | "renew" | "release" | "takeover" | "heartbeat",
  reason?: string,
  signal?: AbortSignal,
): Promise<AgentResult<AgentControlLease>> {
  const trimmed = address.trim();
  if (!trimmed) return { ok: false, error: { kind: "bad_request", message: "empty terminal address" } };
  const res = await postAgentJson(`/api/agents/${encodeURIComponent(trimmed)}/lease`, reason ? { action, reason } : { action }, signal);
  if (!res.ok) return res;
  const parsed = parseControlLease(res.data);
  return parsed ? { ok: true, data: parsed } : { ok: false, error: { kind: "unavailable", message: "invalid lease payload" } };
}
