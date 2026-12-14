// Closed HTTP error classification and fetch-injectable client for Agent Runtime.
import { FORBIDDEN_HOST_OR_ORIGIN_MESSAGE, isAbortError } from "../token.ts";
import { GUARD_MISMATCH_RE, MAX_LEDGER_BATCH_EVENTS } from "./constants.ts";
import type {
  AgentEtagEntry,
  AgentEventsSyncRequest,
  AgentFetch,
  AgentHttpError,
  AgentLedgerSyncSummary,
  AgentQueueDispatchOutcome,
  AgentQueueDispatchRequest,
  AgentQueueDrainOutcome,
  AgentQueueDrainRequest,
  AgentQueueItem,
  AgentQueueList,
  AgentQueuePromoteRequest,
  AgentQueueReorderResult,
  AgentResponseLike,
  AgentResult,
  AgentsListResponse,
  FusedEventsReport,
  TuiAction,
  TuiActionOutcome,
  TuiSnapshot,
} from "./types.ts";
import {
  agentActionUrl,
  agentEventsSyncUrl,
  agentEventsUrl,
  agentQueueDrainUrl,
  agentQueueItemUrl,
  agentQueueListUrl,
  agentQueuePromoteUrl,
  agentQueueReorderUrl,
  agentQueueRequeueUrl,
  agentSnapshotUrl,
  agentsListUrl,
} from "./urls.ts";
import {
  generateQueueIdempotencyKey,
  parseAgentLedgerSyncSummary,
  parseAgentQueueDispatchOutcome,
  parseAgentQueueDrainOutcome,
  parseAgentQueueItem,
  parseAgentQueueItemEnvelope,
  parseAgentQueueList,
  parseAgentQueueReorderResult,
  parseAgentsListResponse,
  parseFusedEventsReport,
  parseTuiActionOutcome,
  parseTuiSnapshot,
  validateAfterKey,
  validateQueueItemId,
  validateQueueKey,
  validateQueueText,
  validateTerminalAddress,
  type JsonObj,
} from "./validators.ts";

interface GetOpts<T> {
  signal?: AbortSignal;
  etagCache?: Map<string, AgentEtagEntry<T>>;
  bypassEtag?: boolean;
  onUnauthorized?: () => void;
  isCurrent?: () => boolean;
}

interface MutOpts {
  signal?: AbortSignal;
  onUnauthorized?: () => void;
}

export function classifyAgentHttpError(
  status: number | null,
  detail: string,
  access: "read" | "write",
): AgentHttpError {
  if (status === null) return { kind: "network", message: detail || "无法连接到服务端" };
  if (status === 401)
    return { kind: "unauthorized", message: detail || "认证已失效（HTTP 401），请重新提供 Token" };
  if (status === 403) {
    if (/external/i.test(detail))
      return {
        kind: "forbidden_external",
        message: detail || "只读权限禁止访问非 Spawn 托管的外部终端（HTTP 403）",
      };
    if (access === "write" || /read-only viewer/i.test(detail))
      return {
        kind: "forbidden_readonly",
        message: detail || "只读权限受限（HTTP 403）：ReadOnlyViewer 禁止执行变更动作",
      };
    return { kind: "forbidden_origin", message: detail || FORBIDDEN_HOST_OR_ORIGIN_MESSAGE };
  }
  if (status === 404)
    return { kind: "not_found", message: detail || "目标终端不存在或已退出（HTTP 404）" };
  if (status === 409) {
    if (/guard[_ ]mismatch/i.test(detail)) {
      const m = GUARD_MISMATCH_RE.exec(detail);
      return {
        kind: "guard_mismatch",
        message: detail,
        expectedGuard: m ? m[1] : null,
        actualGuard: m ? m[2] : null,
      };
    }
    if (/unobservable_selection|requires styled vt fidelity/i.test(detail))
      return { kind: "unobservable_selection", message: detail };
    if (/idempotency key/i.test(detail)) return { kind: "idempotency_conflict", message: detail };
    return { kind: "state_conflict", message: detail || "终端状态冲突（HTTP 409）" };
  }
  if (status === 400 || status === 413 || status === 415)
    return { kind: "bad_request", message: detail || `请求参数无效（HTTP ${status}）` };
  return { kind: "unavailable", message: detail || `服务暂不可用（HTTP ${status}）` };
}

async function readErrorDetail(response: AgentResponseLike): Promise<string> {
  try {
    const body = await response.json();
    if (
      body !== null &&
      typeof body === "object" &&
      !Array.isArray(body) &&
      typeof (body as JsonObj).error === "string"
    ) {
      return (body as JsonObj).error as string;
    }
  } catch {
    /* non-JSON error body */
  }
  return "";
}

const badRequest = (message: string): AgentResult<never> => ({
  ok: false,
  error: { kind: "bad_request", message },
});
const invalidAddress = (address: string): AgentResult<never> | null =>
  validateTerminalAddress(address) ? null : badRequest(`非法终端地址：${address}`);
const guardForceConflict = (req: {
  expected_guard?: string;
  force?: boolean;
}): AgentResult<never> | null =>
  req.expected_guard !== undefined && req.force
    ? badRequest("expected_guard 与 force=true 不能同时使用")
    : null;
const staleAbort = (): DOMException => new DOMException("The operation was aborted.", "AbortError");

function builtUrlOrError(
  build: () => string,
  fallback: string,
): { ok: true; url: string } | { ok: false; error: AgentHttpError } {
  try {
    return { ok: true, url: build() };
  } catch (err) {
    return {
      ok: false,
      error: { kind: "bad_request", message: err instanceof Error ? err.message : fallback },
    };
  }
}

async function getAgentJson<T>(
  fetcher: AgentFetch,
  baseHeaders: Record<string, string>,
  url: string,
  parse: (raw: unknown) => T,
  options: GetOpts<T> = {},
): Promise<AgentResult<T>> {
  const stillCurrent = () => !options.signal?.aborted && (options.isCurrent?.() ?? true);
  if (!stillCurrent()) throw staleAbort();
  const cached = !options.bypassEtag ? options.etagCache?.get(url) : undefined;
  const headers: Record<string, string> = {
    Accept: "application/json",
    ...baseHeaders,
    "Cache-Control": options.bypassEtag ? "no-cache" : "max-age=1",
    ...(cached ? { "If-None-Match": cached.etag } : {}),
  };
  let response: AgentResponseLike;
  try {
    response = await fetcher(url, {
      method: "GET",
      signal: options.signal,
      cache: "no-store",
      headers,
    });
  } catch (cause) {
    if (isAbortError(cause) || !stillCurrent()) throw staleAbort();
    return {
      ok: false,
      error: classifyAgentHttpError(
        null,
        cause instanceof Error ? cause.message : "网络请求失败",
        "read",
      ),
    };
  }
  if (!stillCurrent()) throw staleAbort();
  if (response.status === 304 && cached) {
    await response.arrayBuffer().catch(() => undefined);
    if (!stillCurrent()) throw staleAbort();
    return { ok: true, data: cached.data };
  }
  if (response.status === 401) {
    const detail = await readErrorDetail(response);
    if (!stillCurrent()) throw staleAbort();
    options.onUnauthorized?.();
    return { ok: false, error: classifyAgentHttpError(401, detail, "read") };
  }
  if (!response.ok) {
    const detail = await readErrorDetail(response);
    if (!stillCurrent()) throw staleAbort();
    return { ok: false, error: classifyAgentHttpError(response.status, detail, "read") };
  }
  let raw: unknown;
  try {
    raw = await response.json();
  } catch {
    if (!stillCurrent()) throw staleAbort();
    return {
      ok: false,
      error: { kind: "unavailable", message: "服务端返回了无法解析的 JSON 响应" },
    };
  }
  if (!stillCurrent()) throw staleAbort();
  try {
    const parsed = parse(raw);
    if (!stillCurrent()) throw staleAbort();
    const etag = response.headers.get("ETag");
    if (etag && options.etagCache) options.etagCache.set(url, { etag, data: parsed });
    else options.etagCache?.delete(url);
    return { ok: true, data: parsed };
  } catch (err) {
    if (isAbortError(err) || !stillCurrent()) throw staleAbort();
    return {
      ok: false,
      error: {
        kind: "unavailable",
        message: err instanceof Error ? err.message : "响应数据格式校验失败",
      },
    };
  }
}

async function mutateAgentJson<T>(
  fetcher: AgentFetch,
  baseHeaders: Record<string, string>,
  url: string,
  method: "POST" | "PATCH" | "DELETE",
  parse: (raw: unknown) => T,
  options: MutOpts & { body?: unknown; idempotencyKey?: string; invalidJsonMessage?: string } = {},
): Promise<AgentResult<T>> {
  const headers: Record<string, string> = {
    Accept: "application/json",
    ...baseHeaders,
    ...(options.idempotencyKey !== undefined ? { "Idempotency-Key": options.idempotencyKey } : {}),
    ...(options.body !== undefined ? { "Content-Type": "application/json" } : {}),
  };
  const init: RequestInit = {
    method,
    signal: options.signal,
    cache: "no-store",
    headers,
    ...(options.body !== undefined ? { body: JSON.stringify(options.body) } : {}),
  };
  let response: AgentResponseLike;
  try {
    response = await fetcher(url, init);
  } catch (cause) {
    if (isAbortError(cause)) throw cause;
    return {
      ok: false,
      error: classifyAgentHttpError(
        null,
        cause instanceof Error ? cause.message : "网络请求失败",
        "write",
      ),
    };
  }
  if (response.status === 401) {
    const detail = await readErrorDetail(response);
    if (options.signal?.aborted) throw staleAbort();
    options.onUnauthorized?.();
    return { ok: false, error: classifyAgentHttpError(401, detail, "write") };
  }
  if (!response.ok)
    return {
      ok: false,
      error: classifyAgentHttpError(response.status, await readErrorDetail(response), "write"),
    };
  let raw: unknown;
  try {
    raw = await response.json();
  } catch {
    return {
      ok: false,
      error: {
        kind: "unavailable",
        message: options.invalidJsonMessage ?? "服务端返回了无法解析的 JSON 响应",
      },
    };
  }
  try {
    return { ok: true, data: parse(raw) };
  } catch (err) {
    return {
      ok: false,
      error: {
        kind: "unavailable",
        message: err instanceof Error ? err.message : "操作结果校验失败",
      },
    };
  }
}

export const fetchAgentsWithFetch = (
  fetcher: AgentFetch,
  headers: Record<string, string>,
  includeAll: boolean,
  options: GetOpts<AgentsListResponse> = {},
): Promise<AgentResult<AgentsListResponse>> =>
  getAgentJson(fetcher, headers, agentsListUrl(includeAll), parseAgentsListResponse, options);

export async function fetchAgentSnapshotWithFetch(
  fetcher: AgentFetch,
  headers: Record<string, string>,
  address: string,
  options: GetOpts<TuiSnapshot> = {},
): Promise<AgentResult<TuiSnapshot>> {
  return (
    invalidAddress(address) ??
    getAgentJson(fetcher, headers, agentSnapshotUrl(address), parseTuiSnapshot, options)
  );
}

export async function fetchAgentEventsWithFetch(
  fetcher: AgentFetch,
  headers: Record<string, string>,
  address: string,
  options: GetOpts<FusedEventsReport> & { limit?: number; afterKey?: string | null } = {},
): Promise<AgentResult<FusedEventsReport>> {
  const bad = invalidAddress(address);
  if (bad) return bad;
  const built = builtUrlOrError(
    () => agentEventsUrl(address, { limit: options.limit, afterKey: options.afterKey }),
    "非法事件流查询参数",
  );
  return built.ok
    ? getAgentJson(fetcher, headers, built.url, parseFusedEventsReport, options)
    : built;
}

export async function postAgentActionWithFetch(
  fetcher: AgentFetch,
  headers: Record<string, string>,
  address: string,
  action: TuiAction,
  options: MutOpts = {},
): Promise<AgentResult<TuiActionOutcome>> {
  return (
    invalidAddress(address) ??
    mutateAgentJson(fetcher, headers, agentActionUrl(address), "POST", parseTuiActionOutcome, {
      body: action,
      ...options,
      invalidJsonMessage: "服务端返回了无法解析的操作结果",
    })
  );
}

export async function fetchAgentQueueListWithFetch(
  fetcher: AgentFetch,
  headers: Record<string, string>,
  address: string,
  options: GetOpts<AgentQueueList> & { all?: boolean; limit?: number } = {},
): Promise<AgentResult<AgentQueueList>> {
  const bad = invalidAddress(address);
  if (bad) return bad;
  const built = builtUrlOrError(
    () => agentQueueListUrl(address, { all: options.all, limit: options.limit }),
    "非法队列查询参数",
  );
  return built.ok ? getAgentJson(fetcher, headers, built.url, parseAgentQueueList, options) : built;
}

export async function fetchAgentQueueItemWithFetch(
  fetcher: AgentFetch,
  headers: Record<string, string>,
  address: string,
  id: number,
  options: GetOpts<AgentQueueItem> = {},
): Promise<AgentResult<AgentQueueItem>> {
  const built = builtUrlOrError(() => agentQueueItemUrl(address, id), "非法队列项参数");
  return built.ok
    ? getAgentJson(fetcher, headers, built.url, (raw) => parseAgentQueueItem(raw), options)
    : built;
}

export async function postAgentQueueDispatchWithFetch(
  fetcher: AgentFetch,
  headers: Record<string, string>,
  address: string,
  request: AgentQueueDispatchRequest,
  options: MutOpts & { extraHeaders?: Record<string, string> } = {},
): Promise<AgentResult<AgentQueueDispatchOutcome>> {
  const bad = invalidAddress(address) ?? guardForceConflict(request);
  if (bad) return bad;
  if (request.mode === "queue" && (request.expected_guard !== undefined || request.force)) {
    return badRequest("queue 模式不接受 expected_guard 或 force");
  }
  const key = request.key ?? generateQueueIdempotencyKey("webq");
  const keyCheck = validateQueueKey(key);
  if (!keyCheck.ok) return badRequest(keyCheck.message);
  const allowEmpty = request.mode === "interrupt";
  const rawText = request.text ?? "";
  if (!(allowEmpty && rawText.length === 0)) {
    const textCheck = validateQueueText(rawText, allowEmpty);
    if (!textCheck.ok) return badRequest(textCheck.message);
  }
  const payload: AgentQueueDispatchRequest = {
    mode: request.mode,
    key,
    ...(request.text !== undefined ? { text: request.text } : {}),
    ...(request.expected_guard !== undefined ? { expected_guard: request.expected_guard } : {}),
    ...(request.force ? { force: true } : {}),
  };
  return mutateAgentJson(
    fetcher,
    options.extraHeaders ? { ...headers, ...options.extraHeaders } : headers,
    agentQueueListUrl(address),
    "POST",
    parseAgentQueueDispatchOutcome,
    {
      body: payload,
      idempotencyKey: key,
      signal: options.signal,
      onUnauthorized: options.onUnauthorized,
    },
  );
}

export async function patchAgentQueueItemWithFetch(
  fetcher: AgentFetch,
  headers: Record<string, string>,
  address: string,
  id: number,
  text: string,
  options: MutOpts = {},
): Promise<AgentResult<AgentQueueItem>> {
  const built = builtUrlOrError(() => agentQueueItemUrl(address, id), "非法队列项参数");
  if (!built.ok) return built;
  const textCheck = validateQueueText(text, false);
  if (!textCheck.ok) return badRequest(textCheck.message);
  return mutateAgentJson(fetcher, headers, built.url, "PATCH", parseAgentQueueItemEnvelope, {
    body: { text },
    ...options,
  });
}

export async function deleteAgentQueueItemWithFetch(
  fetcher: AgentFetch,
  headers: Record<string, string>,
  address: string,
  id: number,
  options: MutOpts = {},
): Promise<AgentResult<AgentQueueItem>> {
  const built = builtUrlOrError(() => agentQueueItemUrl(address, id), "非法队列项参数");
  return built.ok
    ? mutateAgentJson(fetcher, headers, built.url, "DELETE", parseAgentQueueItemEnvelope, options)
    : built;
}

export async function postAgentQueueReorderWithFetch(
  fetcher: AgentFetch,
  headers: Record<string, string>,
  address: string,
  id: number,
  beforeId: number | null,
  options: MutOpts = {},
): Promise<AgentResult<AgentQueueReorderResult>> {
  const built = builtUrlOrError(() => agentQueueReorderUrl(address, id), "非法重排参数");
  if (!built.ok) return built;
  if (beforeId !== null && (!validateQueueItemId(beforeId) || beforeId === id)) {
    return badRequest(
      beforeId === id ? "不能将队列项移动到自身之前" : `无效的 before_id: ${beforeId}`,
    );
  }
  return mutateAgentJson(fetcher, headers, built.url, "POST", parseAgentQueueReorderResult, {
    body: { before_id: beforeId },
    ...options,
  });
}

export async function postAgentQueuePromoteWithFetch(
  fetcher: AgentFetch,
  headers: Record<string, string>,
  address: string,
  id: number,
  request: AgentQueuePromoteRequest = {},
  options: MutOpts = {},
): Promise<AgentResult<AgentQueueDispatchOutcome>> {
  const built = builtUrlOrError(() => agentQueuePromoteUrl(address, id), "非法置顶插队参数");
  if (!built.ok) return built;
  const conflict = guardForceConflict(request);
  if (conflict) return conflict;
  const body: AgentQueuePromoteRequest = {
    ...(request.expected_guard !== undefined ? { expected_guard: request.expected_guard } : {}),
    ...(request.force ? { force: true } : {}),
  };
  return mutateAgentJson(fetcher, headers, built.url, "POST", parseAgentQueueDispatchOutcome, {
    body,
    ...options,
  });
}

export async function postAgentQueueRequeueWithFetch(
  fetcher: AgentFetch,
  headers: Record<string, string>,
  address: string,
  id: number,
  options: MutOpts = {},
): Promise<AgentResult<AgentQueueItem>> {
  const built = builtUrlOrError(() => agentQueueRequeueUrl(address, id), "非法重入队参数");
  return built.ok
    ? mutateAgentJson(fetcher, headers, built.url, "POST", parseAgentQueueItemEnvelope, options)
    : built;
}

export async function postAgentQueueDrainWithFetch(
  fetcher: AgentFetch,
  headers: Record<string, string>,
  address: string,
  request: AgentQueueDrainRequest = {},
  options: MutOpts = {},
): Promise<AgentResult<AgentQueueDrainOutcome>> {
  const bad = invalidAddress(address) ?? guardForceConflict(request);
  if (bad) return bad;
  const body: AgentQueueDrainRequest = {
    ...(request.expected_guard !== undefined ? { expected_guard: request.expected_guard } : {}),
    ...(request.force ? { force: true } : {}),
  };
  return mutateAgentJson(
    fetcher,
    headers,
    agentQueueDrainUrl(address),
    "POST",
    parseAgentQueueDrainOutcome,
    { body, ...options },
  );
}

export async function postAgentEventsSyncWithFetch(
  fetcher: AgentFetch,
  headers: Record<string, string>,
  address: string,
  request: AgentEventsSyncRequest = {},
  options: MutOpts = {},
): Promise<AgentResult<AgentLedgerSyncSummary>> {
  const bad = invalidAddress(address);
  if (bad) return bad;
  if (
    request.limit !== undefined &&
    (!Number.isInteger(request.limit) ||
      request.limit < 1 ||
      request.limit > MAX_LEDGER_BATCH_EVENTS)
  ) {
    return badRequest(`sync limit 须在 1..=${MAX_LEDGER_BATCH_EVENTS} 之间`);
  }
  if (request.after_key !== undefined && !validateAfterKey(request.after_key))
    return badRequest("无效的 after_key 游标");
  const body: AgentEventsSyncRequest = {
    ...(request.limit !== undefined ? { limit: request.limit } : {}),
    ...(request.after_key !== undefined ? { after_key: request.after_key } : {}),
  };
  return mutateAgentJson(
    fetcher,
    headers,
    agentEventsSyncUrl(address),
    "POST",
    parseAgentLedgerSyncSummary,
    { body, ...options },
  );
}
