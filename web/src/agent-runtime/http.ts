// Closed HTTP error classification and the fetch-injectable client.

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
  AgentQueueEditRequest,
  AgentQueueItem,
  AgentQueueList,
  AgentQueuePromoteRequest,
  AgentQueueReorderRequest,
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

/** Map an HTTP status + server `error` message into a closed `AgentHttpError` variant. */
export function classifyAgentHttpError(
  status: number | null,
  detail: string,
  access: "read" | "write",
): AgentHttpError {
  if (status === null) {
    return { kind: "network", message: detail || "无法连接到服务端" };
  }
  if (status === 401) {
    return {
      kind: "unauthorized",
      message: detail || "认证已失效（HTTP 401），请重新提供 Token",
    };
  }
  if (status === 403) {
    if (/external/i.test(detail)) {
      return {
        kind: "forbidden_external",
        message: detail || "只读权限禁止访问非 Spawn 托管的外部终端（HTTP 403）",
      };
    }
    if (access === "write" || /read-only viewer/i.test(detail)) {
      return {
        kind: "forbidden_readonly",
        message: detail || "只读权限受限（HTTP 403）：ReadOnlyViewer 禁止执行变更动作",
      };
    }
    return {
      kind: "forbidden_origin",
      message: detail || FORBIDDEN_HOST_OR_ORIGIN_MESSAGE,
    };
  }
  if (status === 404) {
    return { kind: "not_found", message: detail || "目标终端不存在或已退出（HTTP 404）" };
  }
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
    if (/unobservable_selection|requires styled vt fidelity/i.test(detail)) {
      return { kind: "unobservable_selection", message: detail };
    }
    if (/idempotency key/i.test(detail)) {
      return { kind: "idempotency_conflict", message: detail };
    }
    return { kind: "state_conflict", message: detail || "终端状态冲突（HTTP 409）" };
  }
  if (status === 400 || status === 413 || status === 415) {
    return { kind: "bad_request", message: detail || `请求参数无效（HTTP ${status}）` };
  }
  return {
    kind: "unavailable",
    message: detail || `服务暂不可用（HTTP ${status}）`,
  };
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
    // Non-JSON error body: fallback to HTTP status message.
  }
  return "";
}

function badRequest(message: string): AgentResult<never> {
  return { ok: false, error: { kind: "bad_request", message } };
}

/** The refusal for an address that cannot be a terminal, else null. */
function invalidAddress(address: string): AgentResult<never> | null {
  return validateTerminalAddress(address) ? null : badRequest(`非法终端地址：${address}`);
}

/** The refusal for a request that names both a guard and force, else null. */
function guardForceConflict(request: {
  expected_guard?: string;
  force?: boolean;
}): AgentResult<never> | null {
  return request.expected_guard !== undefined && request.force
    ? badRequest("expected_guard 与 force=true 不能同时使用")
    : null;
}

/** The URL, or the closed bad_request refusal when building it throws. */
function builtUrlOrError(
  build: () => string,
  fallback: string,
): { ok: true; url: string } | { ok: false; error: AgentHttpError } {
  try {
    return { ok: true, url: build() };
  } catch (err) {
    return {
      ok: false,
      error: {
        kind: "bad_request",
        message: err instanceof Error ? err.message : fallback,
      },
    };
  }
}

function staleAgentAbort(): DOMException {
  return new DOMException("The operation was aborted.", "AbortError");
}

async function getAgentJson<T>(
  fetcher: AgentFetch,
  baseHeaders: Record<string, string>,
  url: string,
  parse: (raw: unknown) => T,
  options: {
    signal?: AbortSignal;
    etagCache?: Map<string, AgentEtagEntry<T>>;
    bypassEtag?: boolean;
    onUnauthorized?: () => void;
    isCurrent?: () => boolean;
  } = {},
): Promise<AgentResult<T>> {
  const stillCurrent = () =>
    !options.signal?.aborted && (options.isCurrent?.() ?? true);
  if (!stillCurrent()) throw staleAgentAbort();
  const cached = !options.bypassEtag ? options.etagCache?.get(url) : undefined;
  const headers: Record<string, string> = {
    Accept: "application/json",
    ...baseHeaders,
    "Cache-Control": options.bypassEtag ? "no-cache" : "max-age=1",
  };
  if (cached) {
    headers["If-None-Match"] = cached.etag;
  }
  let response: AgentResponseLike;
  try {
    response = await fetcher(url, {
      method: "GET",
      signal: options.signal,
      cache: "no-store",
      headers,
    });
  } catch (cause) {
    if (isAbortError(cause) || !stillCurrent()) throw staleAgentAbort();
    return {
      ok: false,
      error: classifyAgentHttpError(
        null,
        cause instanceof Error ? cause.message : "网络请求失败",
        "read",
      ),
    };
  }
  if (!stillCurrent()) throw staleAgentAbort();
  if (response.status === 304 && cached) {
    await response.arrayBuffer().catch(() => undefined);
    if (!stillCurrent()) throw staleAgentAbort();
    return { ok: true, data: cached.data };
  }
  if (response.status === 401) {
    const detail = await readErrorDetail(response);
    // PR #506 R3 R2-3 + PR #513 R2 P1-1: abort or auth-epoch change during
    // body read must abort before emitting `onUnauthorized`.
    if (!stillCurrent()) {
      throw staleAgentAbort();
    }
    options.onUnauthorized?.();
    return { ok: false, error: classifyAgentHttpError(401, detail, "read") };
  }
  if (!response.ok) {
    const detail = await readErrorDetail(response);
    if (!stillCurrent()) throw staleAgentAbort();
    return {
      ok: false,
      error: classifyAgentHttpError(response.status, detail, "read"),
    };
  }
  let raw: unknown;
  try {
    raw = await response.json();
  } catch {
    if (!stillCurrent()) throw staleAgentAbort();
    return {
      ok: false,
      error: {
        kind: "unavailable",
        message: "服务端返回了无法解析的 JSON 响应",
      },
    };
  }
  if (!stillCurrent()) throw staleAgentAbort();
  try {
    const parsed = parse(raw);
    if (!stillCurrent()) throw staleAgentAbort();
    const etag = response.headers.get("ETag");
    if (etag && options.etagCache) {
      options.etagCache.set(url, { etag, data: parsed });
    } else if (options.etagCache) {
      options.etagCache.delete(url);
    }
    return { ok: true, data: parsed };
  } catch (err) {
    if (isAbortError(err) || !stillCurrent()) throw staleAgentAbort();
    return {
      ok: false,
      error: {
        kind: "unavailable",
        message: err instanceof Error ? err.message : "响应数据格式校验失败",
      },
    };
  }
}

export async function fetchAgentsWithFetch(
  fetcher: AgentFetch,
  headers: Record<string, string>,
  includeAll: boolean,
  options: {
    signal?: AbortSignal;
    etagCache?: Map<string, AgentEtagEntry<AgentsListResponse>>;
    bypassEtag?: boolean;
    onUnauthorized?: () => void;
    isCurrent?: () => boolean;
  } = {},
): Promise<AgentResult<AgentsListResponse>> {
  return getAgentJson(
    fetcher,
    headers,
    agentsListUrl(includeAll),
    parseAgentsListResponse,
    options,
  );
}

export async function fetchAgentSnapshotWithFetch(
  fetcher: AgentFetch,
  headers: Record<string, string>,
  address: string,
  options: {
    signal?: AbortSignal;
    etagCache?: Map<string, AgentEtagEntry<TuiSnapshot>>;
    bypassEtag?: boolean;
    onUnauthorized?: () => void;
    isCurrent?: () => boolean;
  } = {},
): Promise<AgentResult<TuiSnapshot>> {
  const badAddress = invalidAddress(address);
  if (badAddress) return badAddress;
  return getAgentJson(
    fetcher,
    headers,
    agentSnapshotUrl(address),
    parseTuiSnapshot,
    options,
  );
}

export async function fetchAgentEventsWithFetch(
  fetcher: AgentFetch,
  headers: Record<string, string>,
  address: string,
  options: {
    limit?: number;
    afterKey?: string | null;
    signal?: AbortSignal;
    etagCache?: Map<string, AgentEtagEntry<FusedEventsReport>>;
    bypassEtag?: boolean;
    onUnauthorized?: () => void;
    isCurrent?: () => boolean;
  } = {},
): Promise<AgentResult<FusedEventsReport>> {
  const badAddress = invalidAddress(address);
  if (badAddress) return badAddress;
  const built = builtUrlOrError(
    () => agentEventsUrl(address, {
      limit: options.limit,
      afterKey: options.afterKey,
    }),
    "非法事件流查询参数",
  );
  if (!built.ok) return built;
  return getAgentJson(fetcher, headers, built.url, parseFusedEventsReport, {
    signal: options.signal,
    etagCache: options.etagCache,
    bypassEtag: options.bypassEtag,
    onUnauthorized: options.onUnauthorized,
    isCurrent: options.isCurrent,
  });
}

async function mutateAgentJson<T>(
  fetcher: AgentFetch,
  baseHeaders: Record<string, string>,
  url: string,
  method: "POST" | "PATCH" | "DELETE",
  parse: (raw: unknown) => T,
  options: {
    body?: unknown;
    idempotencyKey?: string;
    signal?: AbortSignal;
    onUnauthorized?: () => void;
    invalidJsonMessage?: string;
    parseErrorMessage?: string;
  } = {},
): Promise<AgentResult<T>> {
  const headers: Record<string, string> = {
    Accept: "application/json",
    ...baseHeaders,
  };
  const init: RequestInit = {
    method,
    signal: options.signal,
    cache: "no-store",
    headers,
  };
  if (options.idempotencyKey !== undefined) {
    headers["Idempotency-Key"] = options.idempotencyKey;
  }
  if (options.body !== undefined) {
    headers["Content-Type"] = "application/json";
    init.body = JSON.stringify(options.body);
  }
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
    // PR #506 R3 R2-3: same aborted-signal precedence as the read path —
    // an abort landing while the deferred 401 body is read wins over the
    // unauthorized callback (no TokenGate side effect for a cancelled write).
    if (options.signal?.aborted) {
      throw new DOMException("The operation was aborted.", "AbortError");
    }
    options.onUnauthorized?.();
    return { ok: false, error: classifyAgentHttpError(401, detail, "write") };
  }
  if (!response.ok) {
    const detail = await readErrorDetail(response);
    return {
      ok: false,
      error: classifyAgentHttpError(response.status, detail, "write"),
    };
  }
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
        message:
          err instanceof Error
            ? err.message
            : (options.parseErrorMessage ?? "操作结果校验失败"),
      },
    };
  }
}

export async function postAgentActionWithFetch(
  fetcher: AgentFetch,
  headers: Record<string, string>,
  address: string,
  action: TuiAction,
  options: {
    signal?: AbortSignal;
    onUnauthorized?: () => void;
  } = {},
): Promise<AgentResult<TuiActionOutcome>> {
  const badAddress = invalidAddress(address);
  if (badAddress) return badAddress;
  return mutateAgentJson(
    fetcher,
    headers,
    agentActionUrl(address),
    "POST",
    parseTuiActionOutcome,
    {
      body: action,
      signal: options.signal,
      onUnauthorized: options.onUnauthorized,
      invalidJsonMessage: "服务端返回了无法解析的操作结果",
    },
  );
}

export async function fetchAgentQueueListWithFetch(
  fetcher: AgentFetch,
  headers: Record<string, string>,
  address: string,
  options: {
    all?: boolean;
    limit?: number;
    signal?: AbortSignal;
    etagCache?: Map<string, AgentEtagEntry<AgentQueueList>>;
    bypassEtag?: boolean;
    onUnauthorized?: () => void;
    isCurrent?: () => boolean;
  } = {},
): Promise<AgentResult<AgentQueueList>> {
  const badAddress = invalidAddress(address);
  if (badAddress) return badAddress;
  const built = builtUrlOrError(
    () => agentQueueListUrl(address, {
      all: options.all,
      limit: options.limit,
    }),
    "非法队列查询参数",
  );
  if (!built.ok) return built;
  return getAgentJson(fetcher, headers, built.url, parseAgentQueueList, {
    signal: options.signal,
    etagCache: options.etagCache,
    bypassEtag: options.bypassEtag,
    onUnauthorized: options.onUnauthorized,
    isCurrent: options.isCurrent,
  });
}

export async function fetchAgentQueueItemWithFetch(
  fetcher: AgentFetch,
  headers: Record<string, string>,
  address: string,
  id: number,
  options: {
    signal?: AbortSignal;
    etagCache?: Map<string, AgentEtagEntry<AgentQueueItem>>;
    bypassEtag?: boolean;
    onUnauthorized?: () => void;
    isCurrent?: () => boolean;
  } = {},
): Promise<AgentResult<AgentQueueItem>> {
  const built = builtUrlOrError(
    () => agentQueueItemUrl(address, id),
    "非法队列项参数",
  );
  if (!built.ok) return built;
  return getAgentJson(
    fetcher,
    headers,
    built.url,
    (raw) => parseAgentQueueItem(raw),
    {
      signal: options.signal,
      etagCache: options.etagCache,
      bypassEtag: options.bypassEtag,
      onUnauthorized: options.onUnauthorized,
      isCurrent: options.isCurrent,
    },
  );
}

export async function postAgentQueueDispatchWithFetch(
  fetcher: AgentFetch,
  headers: Record<string, string>,
  address: string,
  request: AgentQueueDispatchRequest,
  options: {
    signal?: AbortSignal;
    onUnauthorized?: () => void;
    extraHeaders?: Record<string, string>;
  } = {},
): Promise<AgentResult<AgentQueueDispatchOutcome>> {
  const badAddress = invalidAddress(address);
  if (badAddress) return badAddress;
  const conflict = guardForceConflict(request);
  if (conflict) return conflict;
  if (
    request.mode === "queue" &&
    (request.expected_guard !== undefined || request.force)
  ) {
    return {
      ok: false,
      error: { kind: "bad_request", message: "queue 模式不接受 expected_guard 或 force" },
    };
  }
  const key = request.key ?? generateQueueIdempotencyKey("webq");
  const keyCheck = validateQueueKey(key);
  if (!keyCheck.ok) return badRequest(keyCheck.message);
  const allowEmpty = request.mode === "interrupt";
  const rawText = request.text ?? "";
  if (!(allowEmpty && rawText.length === 0)) {
    const textCheck = validateQueueText(rawText, allowEmpty);
    if (!textCheck.ok) {
      return { ok: false, error: { kind: "bad_request", message: textCheck.message } };
    }
  }
  const payload: AgentQueueDispatchRequest = {
    mode: request.mode,
    key,
  };
  if (request.text !== undefined) {
    payload.text = request.text;
  }
  if (request.expected_guard !== undefined) {
    payload.expected_guard = request.expected_guard;
  }
  if (request.force) {
    payload.force = true;
  }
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
  options: {
    signal?: AbortSignal;
    onUnauthorized?: () => void;
  } = {},
): Promise<AgentResult<AgentQueueItem>> {
  const built = builtUrlOrError(
    () => agentQueueItemUrl(address, id),
    "非法队列项参数",
  );
  if (!built.ok) return built;
  const textCheck = validateQueueText(text, false);
  if (!textCheck.ok) return badRequest(textCheck.message);
  const payload: AgentQueueEditRequest = { text };
  return mutateAgentJson(
    fetcher,
    headers,
    built.url,
    "PATCH",
    parseAgentQueueItemEnvelope,
    {
      body: payload,
      signal: options.signal,
      onUnauthorized: options.onUnauthorized,
    },
  );
}

export async function deleteAgentQueueItemWithFetch(
  fetcher: AgentFetch,
  headers: Record<string, string>,
  address: string,
  id: number,
  options: {
    signal?: AbortSignal;
    onUnauthorized?: () => void;
  } = {},
): Promise<AgentResult<AgentQueueItem>> {
  const built = builtUrlOrError(
    () => agentQueueItemUrl(address, id),
    "非法队列项参数",
  );
  if (!built.ok) return built;
  return mutateAgentJson(
    fetcher,
    headers,
    built.url,
    "DELETE",
    parseAgentQueueItemEnvelope,
    {
      signal: options.signal,
      onUnauthorized: options.onUnauthorized,
    },
  );
}

export async function postAgentQueueReorderWithFetch(
  fetcher: AgentFetch,
  headers: Record<string, string>,
  address: string,
  id: number,
  beforeId: number | null,
  options: {
    signal?: AbortSignal;
    onUnauthorized?: () => void;
  } = {},
): Promise<AgentResult<AgentQueueReorderResult>> {
  const built = builtUrlOrError(
    () => agentQueueReorderUrl(address, id),
    "非法重排参数",
  );
  if (!built.ok) return built;
  if (beforeId !== null) {
    if (!validateQueueItemId(beforeId) || beforeId === id) {
      return {
        ok: false,
        error: {
          kind: "bad_request",
          message:
            beforeId === id ? "不能将队列项移动到自身之前" : `无效的 before_id: ${beforeId}`,
        },
      };
    }
  }
  const payload: AgentQueueReorderRequest = { before_id: beforeId };
  return mutateAgentJson(
    fetcher,
    headers,
    built.url,
    "POST",
    parseAgentQueueReorderResult,
    {
      body: payload,
      signal: options.signal,
      onUnauthorized: options.onUnauthorized,
    },
  );
}

export async function postAgentQueuePromoteWithFetch(
  fetcher: AgentFetch,
  headers: Record<string, string>,
  address: string,
  id: number,
  request: AgentQueuePromoteRequest = {},
  options: {
    signal?: AbortSignal;
    onUnauthorized?: () => void;
  } = {},
): Promise<AgentResult<AgentQueueDispatchOutcome>> {
  const built = builtUrlOrError(
    () => agentQueuePromoteUrl(address, id),
    "非法置顶插队参数",
  );
  if (!built.ok) return built;
  const conflict = guardForceConflict(request);
  if (conflict) return conflict;
  const payload: AgentQueuePromoteRequest = {};
  if (request.expected_guard !== undefined) payload.expected_guard = request.expected_guard;
  if (request.force) payload.force = true;
  return mutateAgentJson(
    fetcher,
    headers,
    built.url,
    "POST",
    parseAgentQueueDispatchOutcome,
    {
      body: payload,
      signal: options.signal,
      onUnauthorized: options.onUnauthorized,
    },
  );
}

export async function postAgentQueueRequeueWithFetch(
  fetcher: AgentFetch,
  headers: Record<string, string>,
  address: string,
  id: number,
  options: {
    signal?: AbortSignal;
    onUnauthorized?: () => void;
  } = {},
): Promise<AgentResult<AgentQueueItem>> {
  const built = builtUrlOrError(
    () => agentQueueRequeueUrl(address, id),
    "非法重入队参数",
  );
  if (!built.ok) return built;
  return mutateAgentJson(
    fetcher,
    headers,
    built.url,
    "POST",
    parseAgentQueueItemEnvelope,
    {
      signal: options.signal,
      onUnauthorized: options.onUnauthorized,
    },
  );
}

export async function postAgentQueueDrainWithFetch(
  fetcher: AgentFetch,
  headers: Record<string, string>,
  address: string,
  request: AgentQueueDrainRequest = {},
  options: {
    signal?: AbortSignal;
    onUnauthorized?: () => void;
  } = {},
): Promise<AgentResult<AgentQueueDrainOutcome>> {
  const badAddress = invalidAddress(address);
  if (badAddress) return badAddress;
  const conflict = guardForceConflict(request);
  if (conflict) return conflict;
  const payload: AgentQueueDrainRequest = {};
  if (request.expected_guard !== undefined) payload.expected_guard = request.expected_guard;
  if (request.force) payload.force = true;
  return mutateAgentJson(
    fetcher,
    headers,
    agentQueueDrainUrl(address),
    "POST",
    parseAgentQueueDrainOutcome,
    {
      body: payload,
      signal: options.signal,
      onUnauthorized: options.onUnauthorized,
    },
  );
}

export async function postAgentEventsSyncWithFetch(
  fetcher: AgentFetch,
  headers: Record<string, string>,
  address: string,
  request: AgentEventsSyncRequest = {},
  options: {
    signal?: AbortSignal;
    onUnauthorized?: () => void;
  } = {},
): Promise<AgentResult<AgentLedgerSyncSummary>> {
  const badAddress = invalidAddress(address);
  if (badAddress) return badAddress;
  if (
    request.limit !== undefined &&
    (!Number.isInteger(request.limit) ||
      request.limit < 1 ||
      request.limit > MAX_LEDGER_BATCH_EVENTS)
  ) {
    return {
      ok: false,
      error: {
        kind: "bad_request",
        message: `sync limit 须在 1..=${MAX_LEDGER_BATCH_EVENTS} 之间`,
      },
    };
  }
  if (request.after_key !== undefined && !validateAfterKey(request.after_key)) {
    return {
      ok: false,
      error: { kind: "bad_request", message: "无效的 after_key 游标" },
    };
  }
  const payload: AgentEventsSyncRequest = {};
  if (request.limit !== undefined) payload.limit = request.limit;
  if (request.after_key !== undefined) payload.after_key = request.after_key;
  return mutateAgentJson(
    fetcher,
    headers,
    agentEventsSyncUrl(address),
    "POST",
    parseAgentLedgerSyncSummary,
    {
      body: payload,
      signal: options.signal,
      onUnauthorized: options.onUnauthorized,
    },
  );
}
