// Closed HTTP error classification and fetch-injectable client for Agent Runtime.
import { FORBIDDEN_HOST_OR_ORIGIN_MESSAGE, isAbortError } from "../token.ts";
import { FRESH, SHARED_FOR } from "../validated.ts";
import { GUARD_MISMATCH_RE } from "./constants.ts";
import type {
  AgentEtagEntry,
  AgentFetch,
  AgentHttpError,
  AgentResponseLike,
  AgentResult,
  AgentsListResponse,
  TuiAction,
  TuiActionOutcome,
  TuiSnapshot,
} from "./types.ts";
import * as urls from "./urls.ts";
import * as V from "./validators.ts";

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
  const err = (kind: Exclude<AgentHttpError["kind"], "guard_mismatch">, fallback: string): AgentHttpError => ({
    kind,
    message: detail || fallback,
  });
  if (status === null) return err("network", "无法连接到服务端");
  if (status === 401) return err("unauthorized", "认证已失效（HTTP 401），请重新提供 Token");
  if (status === 403) {
    if (/external/i.test(detail))
      return err("forbidden_external", "只读权限禁止访问非 Spawn 托管的外部终端（HTTP 403）");
    if (access === "write" || /read-only viewer/i.test(detail))
      return err("forbidden_readonly", "只读权限受限（HTTP 403）：ReadOnlyViewer 禁止执行变更动作");
    return err("forbidden_origin", FORBIDDEN_HOST_OR_ORIGIN_MESSAGE);
  }
  if (status === 404) return err("not_found", "目标终端不存在或已退出（HTTP 404）");
  if (status === 409) {
    if (/guard[_ ]mismatch/i.test(detail)) {
      const m = GUARD_MISMATCH_RE.exec(detail);
      return { kind: "guard_mismatch", message: detail, expectedGuard: m ? m[1] : null, actualGuard: m ? m[2] : null };
    }
    if (/unobservable_selection|requires styled vt fidelity/i.test(detail))
      return { kind: "unobservable_selection", message: detail };
    if (/idempotency key/i.test(detail)) return { kind: "idempotency_conflict", message: detail };
    return err("state_conflict", "终端状态冲突（HTTP 409）");
  }
  if (status === 400 || status === 413 || status === 415) return err("bad_request", `请求参数无效（HTTP ${status}）`);
  return err("unavailable", `服务暂不可用（HTTP ${status}）`);
}

async function readErrorDetail(response: AgentResponseLike): Promise<string> {
  try {
    const body = await response.json();
    if (body && typeof body === "object" && !Array.isArray(body) && typeof (body as V.JsonObj).error === "string") {
      return (body as V.JsonObj).error as string;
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
  V.validateTerminalAddress(address) ? null : badRequest(`非法终端地址：${address}`);
const staleAbort = (): DOMException => new DOMException("The operation was aborted.", "AbortError");

async function requestAgentJson<T>(
  fetcher: AgentFetch,
  baseHeaders: Record<string, string>,
  url: string,
  method: "GET" | "POST" | "PATCH" | "DELETE",
  parse: (raw: unknown) => T,
  opts: GetOpts<T> & { body?: unknown; idempotencyKey?: string; invalidJsonMessage?: string } = {},
): Promise<AgentResult<T>> {
  const isRead = method === "GET";
  const access: "read" | "write" = isRead ? "read" : "write";
  const stillCurrent = () => !opts.signal?.aborted && (isRead ? (opts.isCurrent?.() ?? true) : true);
  if (isRead && !stillCurrent()) throw staleAbort();

  const cached = isRead && !opts.bypassEtag ? opts.etagCache?.get(url) : undefined;
  const headers: Record<string, string> = {
    Accept: "application/json",
    ...baseHeaders,
    ...(isRead ? { "Cache-Control": opts.bypassEtag ? FRESH : SHARED_FOR } : {}),
    ...(cached ? { "If-None-Match": cached.etag } : {}),
    ...(opts.idempotencyKey !== undefined ? { "Idempotency-Key": opts.idempotencyKey } : {}),
    ...(opts.body !== undefined ? { "Content-Type": "application/json" } : {}),
  };

  let response: AgentResponseLike;
  try {
    response = await fetcher(url, {
      method,
      signal: opts.signal,
      cache: "no-store",
      headers,
      ...(opts.body !== undefined ? { body: JSON.stringify(opts.body) } : {}),
    });
  } catch (cause) {
    if (isAbortError(cause) || (isRead && !stillCurrent())) throw isRead ? staleAbort() : cause;
    return {
      ok: false,
      error: classifyAgentHttpError(null, cause instanceof Error ? cause.message : "网络请求失败", access),
    };
  }
  if (isRead && !stillCurrent()) throw staleAbort();

  if (isRead && response.status === 304 && cached) {
    await response.arrayBuffer().catch(() => undefined);
    if (!stillCurrent()) throw staleAbort();
    return { ok: true, data: cached.data };
  }
  if (!response.ok) {
    const detail = await readErrorDetail(response);
    if (isRead ? !stillCurrent() : response.status === 401 && opts.signal?.aborted) throw staleAbort();
    if (response.status === 401) opts.onUnauthorized?.();
    return { ok: false, error: classifyAgentHttpError(response.status, detail, access) };
  }

  let raw: unknown;
  try {
    raw = await response.json();
  } catch {
    if (isRead && !stillCurrent()) throw staleAbort();
    return {
      ok: false,
      error: { kind: "unavailable", message: opts.invalidJsonMessage ?? "服务端返回了无法解析的 JSON 响应" },
    };
  }
  if (isRead && !stillCurrent()) throw staleAbort();

  try {
    const parsed = parse(raw);
    if (isRead && !stillCurrent()) throw staleAbort();
    if (isRead && opts.etagCache) {
      const etag = response.headers.get("ETag");
      if (etag) opts.etagCache.set(url, { etag, data: parsed });
      else opts.etagCache.delete(url);
    }
    return { ok: true, data: parsed };
  } catch (err) {
    if (isRead && (isAbortError(err) || !stillCurrent())) throw staleAbort();
    return {
      ok: false,
      error: {
        kind: "unavailable",
        message: err instanceof Error ? err.message : isRead ? "响应数据格式校验失败" : "操作结果校验失败",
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
  requestAgentJson(fetcher, headers, urls.agentsListUrl(includeAll), "GET", V.parseAgentsListResponse, options);

export const fetchAgentSnapshotWithFetch = async (
  fetcher: AgentFetch,
  headers: Record<string, string>,
  address: string,
  options: GetOpts<TuiSnapshot> = {},
): Promise<AgentResult<TuiSnapshot>> =>
  invalidAddress(address) ??
  requestAgentJson(fetcher, headers, urls.agentSnapshotUrl(address), "GET", V.parseTuiSnapshot, options);

export const postAgentActionWithFetch = async (
  fetcher: AgentFetch,
  headers: Record<string, string>,
  address: string,
  action: TuiAction,
  options: MutOpts = {},
): Promise<AgentResult<TuiActionOutcome>> =>
  invalidAddress(address) ??
  requestAgentJson(fetcher, headers, urls.agentActionUrl(address), "POST", V.parseTuiActionOutcome, {
    body: action,
    ...options,
    invalidJsonMessage: "服务端返回了无法解析的操作结果",
  });
