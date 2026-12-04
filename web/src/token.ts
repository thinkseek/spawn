import { getLocale, tr } from "./i18n.ts";

/** The serve token as a credential: what `spawn serve` accepts as
 * `SPAWN_SERVE_TOKEN` (visible ASCII, 1 to 512 characters), so it always
 * fits an `Authorization` header. Anything else is no token: a `?token=`
 * with a newline, a NUL or a non-Latin-1 character would make every
 * `fetch` throw before a request is sent. */
export const TOKEN_PATTERN = /^[!-~]{1,512}$/;

/** A message in the page's locale (the gate and error pages show these). */
function say(zh: string, en: string): string {
  return tr(getLocale(), zh, en);
}

/** `text` when it is a usable token, else null. */
export function serveCredential(text: string | null | undefined): string | null {
  return text != null && TOKEN_PATTERN.test(text) ? text : null;
}

/** What the page does with the token it was given and the one it saved. */
export interface TokenChoice {
  /** The token every API read carries, if any. */
  token: string | null;
  /** Save this one in place of the saved value. */
  save: string | null;
  /** Remove the saved value: it was not a token. */
  clear: boolean;
  /** Why a given or saved value was not used, for the page to show. */
  problem: string | null;
}

/** How a pairing link's fragment starts ([`takeUrlToken`]). */
export const URL_TOKEN_FRAGMENT = "#token=";

/** The token a page address carries, and the address without it.
 *
 * A pairing link carries it in the fragment (`/#token=sd1.…`): a fragment is
 * never sent to the server, so the secret reaches no access log, proxy log
 * or `Referer`. `?token=` (the older form, still what `spawn.env`'s token is
 * opened with) is read when there is no such fragment. Both leave `href`,
 * whichever was read, so neither stays in the address bar or the history.
 * A fragment that is not `#token=…` (a route, `#/fleet`) is kept. */
export function takeUrlToken(address: string): { token: string | null; href: string } {
  const url = new URL(address);
  let token = url.searchParams.get("token");
  url.searchParams.delete("token");
  if (url.hash.startsWith(URL_TOKEN_FRAGMENT)) {
    const raw = url.hash.slice(URL_TOKEN_FRAGMENT.length);
    try {
      token = decodeURIComponent(raw);
    } catch {
      // Not percent-encoded text: taken as it stands.
      token = raw;
    }
    url.hash = "";
  }
  return { token, href: url.toString() };
}

/** Decide from the page address's token (`fromUrl`, [`takeUrlToken`]) and
 * the saved value (`saved`). A usable one from the address wins and is
 * saved; an unusable one is neither saved nor sent. An unusable saved value
 * is removed. */
export function chooseToken(fromUrl: string | null, saved: string | null): TokenChoice {
  const given = serveCredential(fromUrl);
  const kept = serveCredential(saved);
  const problems: string[] = [];
  if (fromUrl !== null && given === null) {
    problems.push("the token in the address is not a token (visible ASCII, at most 512 characters) and was not saved");
  }
  if (saved !== null && kept === null) {
    problems.push("the saved token was not a token and was removed");
  }
  return {
    token: given ?? kept,
    save: given,
    clear: saved !== null && kept === null && given === null,
    problem: problems.length > 0 ? `${problems.join("; ")}.` : null,
  };
}

/** LocalStorage key holding the persisted serve token across tabs and reloads. */
export const TOKEN_KEY = "spawn.serve.token";

/** Closed reason why the page currently asks for the serve token. */
export type AuthPromptReason = "missing_token" | "rejected_token" | "invalid_token";

/** Closed outcome of probing `GET /api/overview`. */
export type AuthProbeResult =
  | { kind: "authenticated" }
  | { kind: "needs_token" }
  | { kind: "forbidden"; message: string }
  | { kind: "unreachable"; message: string };

/** Closed authentication gate state for the web console. */
export type AuthGateState =
  | { kind: "checking" }
  | { kind: "authenticated"; hasStoredToken: boolean }
  | { kind: "needs_token"; reason: AuthPromptReason; problem: string | null; hasStoredToken: boolean }
  | { kind: "forbidden"; message: string; hasStoredToken: boolean }
  | { kind: "unreachable"; message: string; hasStoredToken: boolean };

/** Closed result of validating user-entered token text before probing the server. */
export type TokenSubmitValidation =
  | { ok: true; token: string }
  | { ok: false; message: string };

/** Closed result of probing `/api/overview` with a candidate token. */
export type TokenVerifyResult =
  | { ok: true }
  | { ok: false; message: string };

/** Closed outcome of verifying and applying a candidate token in the browser. */
export type ApplyTokenResult =
  | { kind: "applied" }
  | { kind: "error"; message: string }
  | { kind: "stale" };

/** Canonical auth synchronization events emitted at HTTP boundaries or storage events. */
export type AuthSyncEvent =
  | { kind: "unauthorized" }
  | { kind: "signed_out" }
  | { kind: "token_updated"; token: string };

export const FORBIDDEN_HOST_OR_ORIGIN_MESSAGE =
  "访问被服务端拒绝（HTTP 403）：当前 Host 或 Origin 未获服务端允许，请确认访问域名或代理 Host/Origin 配置。";

export function isAbortError(cause: unknown): boolean {
  return (
    (cause instanceof DOMException || cause instanceof Error) &&
    cause.name === "AbortError"
  );
}

/** Structural response interface for pure fetch-based auth probing and unit tests. */
export interface AuthFetchResponse {
  ok: boolean;
  status: number;
  headers?: { get(name: string): string | null };
  json(): Promise<unknown>;
  arrayBuffer(): Promise<ArrayBuffer>;
}

export type AuthFetch = (url: string, init: RequestInit) => Promise<AuthFetchResponse>;

/** Validate and trim an interactive single-token login submission. */
export function validateSubmittedToken(raw: string): TokenSubmitValidation {
  const trimmed = raw.trim();
  if (trimmed.length === 0) {
    return { ok: false, message: say("请输入令牌", "Enter a token") };
  }
  const credential = serveCredential(trimmed);
  if (credential === null) {
    return {
      ok: false,
      message: say("令牌格式不正确（1–512 个可见 ASCII 字符，不含空格或换行）", "Invalid token (1–512 visible ASCII characters, no spaces or line breaks)"),
    };
  }
  return { ok: true, token: credential };
}

/** Map a 401 failure into whether the browser had no token, a bad format, or a rejected one. */
export function unauthorizedReason(hasToken: boolean, problem: string | null = null): AuthPromptReason {
  if (hasToken) return "rejected_token";
  return problem ? "invalid_token" : "missing_token";
}

function isPlainJsonObject(value: unknown): boolean {
  return value !== null && typeof value === "object" && !Array.isArray(value);
}

/** Probe `/api/overview` with the supplied headers and classify the closed auth outcome. */
export async function probeAuthWithFetch(
  fetcher: AuthFetch,
  headers: Record<string, string>,
  signal?: AbortSignal,
  onPayload?: (payload: unknown, etag: string | null) => void,
): Promise<AuthProbeResult> {
  try {
    const response = await fetcher("/api/overview", {
      signal,
      cache: "no-store",
      headers,
    });
    if (response.status === 401) {
      await response.arrayBuffer().catch(() => undefined);
      return { kind: "needs_token" };
    }
    if (response.status === 403) {
      await response.arrayBuffer().catch(() => undefined);
      return {
        kind: "forbidden",
        message: FORBIDDEN_HOST_OR_ORIGIN_MESSAGE,
      };
    }
    if (response.status === 304) {
      await response.arrayBuffer().catch(() => undefined);
      return { kind: "authenticated" };
    }
    if (!response.ok) {
      await response.arrayBuffer().catch(() => undefined);
      return {
        kind: "unreachable",
        message: say(`服务端返回异常状态（HTTP ${response.status}），请稍后重试。`, `The server answered HTTP ${response.status}; try again shortly.`),
      };
    }
    try {
      const payload = await response.json();
      if (!isPlainJsonObject(payload)) {
        return {
          kind: "unreachable",
          message: say("服务端返回了非 JSON 响应，请检查网络或代理后重试。", "The server did not answer with JSON; check the network or proxy and retry."),
        };
      }
      onPayload?.(payload, response.headers?.get("ETag") ?? null);
      return { kind: "authenticated" };
    } catch (cause) {
      if (isAbortError(cause)) throw cause;
      return {
        kind: "unreachable",
        message: say("服务端返回了非 JSON 响应（可能是代理或网关错误），请检查后重试。", "The server did not answer with JSON (likely a proxy or gateway page); check and retry."),
      };
    }
  } catch (cause) {
    if (isAbortError(cause)) throw cause;
    return {
      kind: "unreachable",
      message: cause instanceof Error ? cause.message : say("无法连接到服务端", "Cannot reach the server"),
    };
  }
}

/** Validate syntax, probe `/api/overview` with Bearer auth, and invoke `onVerified` on 200/304 JSON. */
export async function verifyTokenWithFetch(
  raw: string,
  fetcher: AuthFetch,
  onVerified: (token: string) => void,
  signal?: AbortSignal,
  onPayload?: (payload: unknown, etag: string | null) => void,
): Promise<TokenVerifyResult> {
  const checked = validateSubmittedToken(raw);
  if (!checked.ok) {
    return { ok: false, message: checked.message };
  }
  try {
    const response = await fetcher("/api/overview", {
      signal,
      cache: "no-store",
      headers: {
        Accept: "application/json",
        Authorization: `Bearer ${checked.token}`,
      },
    });
    if (response.status === 401) {
      await response.arrayBuffer().catch(() => undefined);
      return {
        ok: false,
        message: say("令牌无效或已过期，请核对后重试。", "Token rejected or expired; check it and retry."),
      };
    }
    if (response.status === 403) {
      await response.arrayBuffer().catch(() => undefined);
      return {
        ok: false,
        message: FORBIDDEN_HOST_OR_ORIGIN_MESSAGE,
      };
    }
    if (response.status === 304) {
      await response.arrayBuffer().catch(() => undefined);
      onVerified(checked.token);
      return { ok: true };
    }
    if (!response.ok) {
      await response.arrayBuffer().catch(() => undefined);
      return {
        ok: false,
        message: say(`服务端返回异常状态（HTTP ${response.status}），请稍后重试。`, `The server answered HTTP ${response.status}; try again shortly.`),
      };
    }
    try {
      const payload = await response.json();
      if (!isPlainJsonObject(payload)) {
        return {
          ok: false,
          message: say("服务端返回了非 JSON 响应，请确认地址后重试。", "The server did not answer with JSON; check the address and retry."),
        };
      }
      onVerified(checked.token);
      onPayload?.(payload, response.headers?.get("ETag") ?? null);
      return { ok: true };
    } catch (cause) {
      if (isAbortError(cause)) throw cause;
      return {
        ok: false,
        message: say("服务端返回了非 JSON 响应（可能是代理或网关错误），请确认后重试。", "The server did not answer with JSON (likely a proxy or gateway page); check and retry."),
      };
    }
  } catch (cause) {
    if (isAbortError(cause)) throw cause;
    return {
      ok: false,
      message: cause instanceof Error ? say(`无法连接服务端：${cause.message}`, `Cannot reach the server: ${cause.message}`) : say("无法连接服务端", "Cannot reach the server"),
    };
  }
}

/** Map a probe result into the closed UI gate state. */
export function authStateFromProbe(
  result: AuthProbeResult,
  hasStoredToken: boolean,
  problem: string | null,
): AuthGateState {
  switch (result.kind) {
    case "authenticated":
      return { kind: "authenticated", hasStoredToken };
    case "needs_token":
      return {
        kind: "needs_token",
        reason: unauthorizedReason(hasStoredToken, problem),
        problem,
        hasStoredToken,
      };
    case "forbidden":
      return {
        kind: "forbidden",
        message: result.message,
        hasStoredToken,
      };
    case "unreachable":
      return {
        kind: "unreachable",
        message: result.message,
        hasStoredToken,
      };
  }
}

/** Transition to the token login gate after an HTTP 401 on an API or SSE response. */
export function authStateOnUnauthorized(
  hasStoredToken: boolean,
  problem: string | null,
): AuthGateState {
  return {
    kind: "needs_token",
    reason: unauthorizedReason(hasStoredToken, problem),
    problem,
    hasStoredToken,
  };
}

/** Classify a cross-tab `storage` event into sign-out, token update, or irrelevant no-op. */
export function classifyStorageTokenEvent(
  key: string | null,
  newValue: string | null,
  currentToken: string | null,
): AuthSyncEvent | null {
  if (key !== null && key !== TOKEN_KEY) return null;
  const next = serveCredential(newValue);
  if (next === null) {
    return currentToken !== null ? { kind: "signed_out" } : null;
  }
  return next !== currentToken ? { kind: "token_updated", token: next } : null;
}

/** Closed client-side role derived from the active credential format.
 * Stateless read-only `sv1.<exp>.<43-char b64url>` tokens are always `viewer`;
 * absent tokens (local open mode) or non-`sv1` credentials are `operator`
 * (still subject to server-side 401/403 enforcement). */
export type SessionRole =
  | { kind: "operator" }
  | { kind: "viewer"; expiresAtMs: number };

const VIEWER_TOKEN_PATTERN = /^sv1\.([1-9][0-9]*)\.([A-Za-z0-9_-]{43})$/;

/** Classify the active serve token into operator vs read-only viewer without network I/O. */
export function classifyTokenRole(token: string | null): SessionRole {
  if (token === null) return { kind: "operator" };
  const match = VIEWER_TOKEN_PATTERN.exec(token);
  if (!match) return { kind: "operator" };
  const expSecs = Number(match[1]);
  if (!Number.isSafeInteger(expSecs)) return { kind: "operator" };
  const expiresAtMs = expSecs * 1_000;
  if (!Number.isSafeInteger(expiresAtMs)) return { kind: "operator" };
  return { kind: "viewer", expiresAtMs };
}
