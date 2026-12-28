import { getLocale, tr } from "./i18n.ts";
import { isRecord } from "./wire.ts";

// Serve token accepted by `SPAWN_SERVE_TOKEN` (visible ASCII, 1..512 chars).
export const TOKEN_PATTERN = /^[!-~]{1,512}$/;
export const URL_TOKEN_FRAGMENT = "#token=";
export const TOKEN_KEY = "spawn.serve.token";
export const FORBIDDEN_HOST_OR_ORIGIN_MESSAGE =
  "访问被服务端拒绝（HTTP 403）：当前 Host 或 Origin 未获服务端允许，请确认访问域名或代理 Host/Origin 配置。";

const say = (zh: string, en: string): string => tr(getLocale(), zh, en);

export const serveCredential = (text: string | null | undefined): string | null =>
  text != null && TOKEN_PATTERN.test(text) ? text : null;

export interface TokenChoice {
  token: string | null;
  save: string | null;
  clear: boolean;
  problem: string | null;
}

export function takeUrlToken(address: string): { token: string | null; href: string } {
  const url = new URL(address);
  let token = url.searchParams.get("token");
  url.searchParams.delete("token");
  if (url.hash.startsWith(URL_TOKEN_FRAGMENT)) {
    const raw = url.hash.slice(URL_TOKEN_FRAGMENT.length);
    try {
      token = decodeURIComponent(raw);
    } catch {
      token = raw;
    }
    url.hash = "";
  }
  return { token, href: url.toString() };
}

export function chooseToken(fromUrl: string | null, saved: string | null): TokenChoice {
  const given = serveCredential(fromUrl);
  const kept = serveCredential(saved);
  const problems: string[] = [];
  if (fromUrl !== null && given === null) {
    problems.push(
      "the token in the address is not a token (visible ASCII, at most 512 characters) and was not saved",
    );
  }
  if (saved !== null && kept === null)
    problems.push("the saved token was not a token and was removed");
  return {
    token: given ?? kept,
    save: given,
    clear: saved !== null && kept === null && given === null,
    problem: problems.length > 0 ? `${problems.join("; ")}.` : null,
  };
}

export type AuthPromptReason = "missing_token" | "rejected_token" | "invalid_token";
export type AuthProbeResult =
  | { kind: "authenticated" }
  | { kind: "needs_token" }
  | { kind: "forbidden"; message: string }
  | { kind: "unreachable"; message: string };
export type AuthGateState =
  | { kind: "checking" }
  | { kind: "authenticated"; hasStoredToken: boolean }
  | {
      kind: "needs_token";
      reason: AuthPromptReason;
      problem: string | null;
      hasStoredToken: boolean;
    }
  | { kind: "forbidden"; message: string; hasStoredToken: boolean }
  | { kind: "unreachable"; message: string; hasStoredToken: boolean };
export type TokenSubmitValidation = { ok: true; token: string } | { ok: false; message: string };
export type TokenVerifyResult = { ok: true } | { ok: false; message: string };
export type ApplyTokenResult =
  | { kind: "applied" }
  | { kind: "error"; message: string }
  | { kind: "stale" };
export type AuthSyncEvent =
  | { kind: "unauthorized" }
  | { kind: "signed_out" }
  | { kind: "token_updated"; token: string };

export const isAbortError = (cause: unknown): boolean =>
  (cause instanceof DOMException || cause instanceof Error) && cause.name === "AbortError";

export interface AuthFetchResponse {
  ok: boolean;
  status: number;
  headers?: { get(name: string): string | null };
  json(): Promise<unknown>;
  arrayBuffer(): Promise<ArrayBuffer>;
}
export type AuthFetch = (url: string, init: RequestInit) => Promise<AuthFetchResponse>;

export function validateSubmittedToken(raw: string): TokenSubmitValidation {
  const trimmed = raw.trim();
  if (!trimmed) return { ok: false, message: say("请输入令牌", "Enter a token") };
  const credential = serveCredential(trimmed);
  if (credential === null) {
    return {
      ok: false,
      message: say(
        "令牌格式不正确（1–512 个可见 ASCII 字符，不含空格或换行）",
        "Invalid token (1–512 visible ASCII characters, no spaces or line breaks)",
      ),
    };
  }
  return { ok: true, token: credential };
}

export const unauthorizedReason = (
  hasToken: boolean,
  problem: string | null = null,
): AuthPromptReason => (hasToken ? "rejected_token" : problem ? "invalid_token" : "missing_token");

export async function probeAuthWithFetch(
  fetcher: AuthFetch,
  headers: Record<string, string>,
  signal?: AbortSignal,
  onPayload?: (payload: unknown, etag: string | null) => void,
): Promise<AuthProbeResult> {
  try {
    const response = await fetcher("/api/overview", { signal, cache: "no-store", headers });
    if (response.status === 401) {
      await response.arrayBuffer().catch(() => undefined);
      return { kind: "needs_token" };
    }
    if (response.status === 403) {
      await response.arrayBuffer().catch(() => undefined);
      return { kind: "forbidden", message: FORBIDDEN_HOST_OR_ORIGIN_MESSAGE };
    }
    if (response.status === 304) {
      await response.arrayBuffer().catch(() => undefined);
      return { kind: "authenticated" };
    }
    if (!response.ok) {
      await response.arrayBuffer().catch(() => undefined);
      return {
        kind: "unreachable",
        message: say(
          `服务端返回异常状态（HTTP ${response.status}），请稍后重试。`,
          `The server answered HTTP ${response.status}; try again shortly.`,
        ),
      };
    }
    try {
      const payload = await response.json();
      if (!isRecord(payload)) {
        return {
          kind: "unreachable",
          message: say(
            "服务端返回了非 JSON 响应，请检查网络或代理后重试。",
            "The server did not answer with JSON; check the network or proxy and retry.",
          ),
        };
      }
      onPayload?.(payload, response.headers?.get("ETag") ?? null);
      return { kind: "authenticated" };
    } catch (cause) {
      if (isAbortError(cause)) throw cause;
      return {
        kind: "unreachable",
        message: say(
          "服务端返回了非 JSON 响应（可能是代理或网关错误），请检查后重试。",
          "The server did not answer with JSON (likely a proxy or gateway page); check and retry.",
        ),
      };
    }
  } catch (cause) {
    if (isAbortError(cause)) throw cause;
    return {
      kind: "unreachable",
      message:
        cause instanceof Error
          ? cause.message
          : say("无法连接到服务端", "Cannot reach the server"),
    };
  }
}

export async function verifyTokenWithFetch(
  raw: string,
  fetcher: AuthFetch,
  onVerified: (token: string) => void,
  signal?: AbortSignal,
  onPayload?: (payload: unknown, etag: string | null) => void,
): Promise<TokenVerifyResult> {
  const checked = validateSubmittedToken(raw);
  if (!checked.ok) return checked;
  let captured: [unknown, string | null] | null = null;
  const result = await probeAuthWithFetch(
    fetcher,
    { Accept: "application/json", Authorization: `Bearer ${checked.token}` },
    signal,
    (payload, etag) => {
      captured = [payload, etag];
    },
  );
  if (result.kind === "authenticated") {
    onVerified(checked.token);
    if (captured) onPayload?.(captured[0], captured[1]);
    return { ok: true };
  }
  if (result.kind === "needs_token") {
    return {
      ok: false,
      message: say("令牌无效或已过期，请核对后重试。", "Token rejected or expired; check it and retry."),
    };
  }
  return { ok: false, message: result.message };
}

export function authStateFromProbe(
  result: AuthProbeResult,
  hasStoredToken: boolean,
  problem: string | null,
): AuthGateState {
  if (result.kind === "authenticated") return { kind: "authenticated", hasStoredToken };
  if (result.kind === "needs_token") return authStateOnUnauthorized(hasStoredToken, problem);
  return { kind: result.kind, message: result.message, hasStoredToken };
}

export const authStateOnUnauthorized = (
  hasStoredToken: boolean,
  problem: string | null,
): AuthGateState => ({
  kind: "needs_token",
  reason: unauthorizedReason(hasStoredToken, problem),
  problem,
  hasStoredToken,
});

export function classifyStorageTokenEvent(
  key: string | null,
  newValue: string | null,
  currentToken: string | null,
): AuthSyncEvent | null {
  if (key !== null && key !== TOKEN_KEY) return null;
  const next = serveCredential(newValue);
  if (next === null) return currentToken !== null ? { kind: "signed_out" } : null;
  return next !== currentToken ? { kind: "token_updated", token: next } : null;
}

export type SessionRole = { kind: "operator" } | { kind: "viewer"; expiresAtMs: number };

const VIEWER_TOKEN_PATTERN = /^sv1\.([1-9][0-9]*)\.([A-Za-z0-9_-]{43})$/;
const TEN_YEARS_MS = 10 * 365 * 24 * 60 * 60 * 1000;

export function classifyTokenRole(token: string | null): SessionRole {
  const match = token === null ? null : VIEWER_TOKEN_PATTERN.exec(token);
  const expiresAtMs = match ? Number(match[1]) * 1_000 : NaN;
  return Number.isSafeInteger(expiresAtMs) && Number.isSafeInteger(Number(match?.[1]))
    ? { kind: "viewer", expiresAtMs }
    : { kind: "operator" };
}

/** Resolve the UI role from the shell's verified session role + read-only flag.
 *  Unknown/loading/default state is always a viewer; an explicit read-only
 *  flag always wins over an operator role. */
export function resolveSessionRole(
  role: SessionRole | undefined,
  readOnly?: boolean,
  nowMs = Date.now(),
): SessionRole {
  if (readOnly === true) {
    return role?.kind === "viewer" ? role : { kind: "viewer", expiresAtMs: nowMs + TEN_YEARS_MS };
  }
  if (role) return role;
  if (readOnly === false) return { kind: "operator" };
  return { kind: "viewer", expiresAtMs: nowMs + TEN_YEARS_MS };
}
