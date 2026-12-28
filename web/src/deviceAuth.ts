import { getLocale, tr } from "./i18n.ts";
import {
  URL_TOKEN_FRAGMENT,
  classifyTokenRole,
  isAbortError,
  serveCredential,
  type ApplyTokenResult,
  type SessionRole,
} from "./token.ts";
import { isRecord, readOptionalTextAny as asString, strictSchema } from "./wire.ts";

const TEN_YEARS_MS = 10 * 365 * 24 * 60 * 60 * 1000;
const PRINCIPALS = ["local_owner", "admin_token", "device_operator", "device_viewer", "readonly_viewer"] as const;
const ROLES = ["operator", "viewer"] as const;
const S = strictSchema();
const sNonEmpty = (v: unknown, p: string): string => {
  if (typeof v !== "string" || !v) throw new Error(`expected non-empty string at ${p}`);
  return v;
};
const tryParse = <T>(fn: (v: unknown, p: string) => T, raw: unknown): T | null => {
  try {
    return fn(raw, "auth");
  } catch {
    return null;
  }
};

const readDevice = S.obj({
  id: sNonEmpty,
  label: "s",
  role: S.oneOf(ROLES),
  user_agent: "s?",
  created_at_ms: "n",
  last_seen_at_ms: "n",
  revoked_at_ms: "n?",
});
const readAuthDevice = S.obj({ id: sNonEmpty, label: "s", role: S.oneOf(ROLES) });
const readAuthSession = S.obj({
  authenticated: "b",
  principal: S.oneOf(PRINCIPALS),
  role: S.oneOf(ROLES),
  can_mutate: "b",
  persistent: "b",
  expires_at_ms: "n?",
  cookie_bound: "b",
  device: S.opt(readAuthDevice),
});

export type DeviceRole = (typeof ROLES)[number];
export type AuthSessionInfo = ReturnType<typeof readAuthSession>;
export type DeviceTokenRecord = ReturnType<typeof readDevice> & { is_current?: boolean };

export interface BindDeviceRequest {
  label?: string;
  role?: DeviceRole;
  set_cookie?: boolean;
  mint_new?: boolean;
}
export interface BindDeviceResponse {
  device: DeviceTokenRecord;
  token?: string;
  reused: boolean;
  cookie_bound: boolean;
}
export type DeviceCookieRequest = Omit<BindDeviceRequest, "set_cookie">;
export interface RevokeFailure {
  status: number;
  message: string;
}
export type CookieBindResult =
  | { kind: "bound"; device: DeviceTokenRecord }
  | { kind: "cookie_not_kept"; device: DeviceTokenRecord; left_active: RevokeFailure | null }
  | { kind: "refused"; status: number; message: string; code?: string }
  | { kind: "stale" };
export interface LogoutDeviceRequest {
  revoke_current?: boolean;
}
export interface LogoutDeviceResponse {
  signed_out: boolean;
  revoked: boolean;
}
export type DeviceAuthFetch = (input: string, init: RequestInit) => Promise<Response>;
export type DeviceAuthResult<T> =
  | { ok: true; data: T }
  | { ok: false; status: number; message: string; code?: string };
export type SignOutResult =
  | { kind: "signed_out"; revoked: boolean }
  | { kind: "revoke_failed"; signedOut: boolean; message: string }
  | { kind: "stale" };

export interface SignOutCoordinatorDeps {
  isAppMounted: () => boolean;
  getToken: () => string | null;
  getEpoch: () => number;
  getSync: () => number;
  getAuthSync?: () => number;
  stopLive: () => void;
  invalidatePendingOps: () => void;
  logout: (body: LogoutDeviceRequest, signal?: AbortSignal) => Promise<DeviceAuthResult<LogoutDeviceResponse>>;
  clearTokenForSignOut: () => boolean;
  onSignedOut: (detail: { problem: string | null }) => void;
  onPendingChange?: (pending: boolean) => void;
}

export function isDeviceTokenFormat(raw: string | null | undefined): boolean {
  const token = serveCredential(typeof raw === "string" ? raw.trim() : raw);
  if (!token || !token.startsWith("sd1.")) return false;
  const parts = token.split(".");
  return parts.length === 3 && parts[1].length > 0 && parts[2].length > 0;
}

const UA_LABELS: ReadonlyArray<[string, string]> = [
  ["ipad", "iPad Browser"],
  ["iphone", "iPhone Browser"],
  ["macintosh", "Mac Browser"],
  ["mac os", "Mac Browser"],
  ["windows", "Windows Browser"],
  ["linux", "Linux Browser"],
];

export function suggestDefaultDeviceLabel(userAgent?: string | null): string {
  const ua = (userAgent ?? "").toLowerCase();
  if (!ua) return "Browser device";
  if (ua.includes("android")) return ua.includes("mobile") ? "Android Phone" : "Android Tablet";
  return UA_LABELS.find(([needle]) => ua.includes(needle))?.[1] ?? "Browser device";
}

export function buildDevicePairingUrl(originHref: string, token: string): string {
  const cleanToken = serveCredential(token);
  if (!cleanToken) throw new Error("Invalid device token");
  const url = new URL(originHref);
  url.pathname = "/";
  url.search = "";
  url.hash = `${URL_TOKEN_FRAGMENT}${encodeURIComponent(cleanToken)}`;
  return url.toString();
}

export function sessionRoleFromAuthSession(
  session: AuthSessionInfo | null,
  fallbackToken: string | null,
  nowMs = Date.now(),
): SessionRole {
  if (!session) return classifyTokenRole(fallbackToken);
  return session.can_mutate || session.role === "operator"
    ? { kind: "operator" }
    : { kind: "viewer", expiresAtMs: session.expires_at_ms ?? nowMs + TEN_YEARS_MS };
}

export function sessionRoleForVerifiedSession(
  session: AuthSessionInfo | null,
  fallbackToken: string | null,
  nowMs = Date.now(),
): SessionRole {
  if (session) return sessionRoleFromAuthSession(session, fallbackToken, nowMs);
  const tokenRole = classifyTokenRole(fallbackToken);
  return tokenRole.kind === "viewer" ? tokenRole : { kind: "viewer", expiresAtMs: nowMs + TEN_YEARS_MS };
}

export const AUTH_SESSION_RETRY_MAX = 5;
export const AUTH_SESSION_TIMEOUT_MS = 10_000;
export const AUTH_SESSION_SLOW_RETRY_MS = 30_000;
export function isTransientAuthSessionError(status: number, code?: string): boolean { return code === "invalid_payload" || status === 0 || status === 408 || status === 425 || status === 429 || status >= 500; }
export function authSessionRetryDelayMs(retry: number): number | null { return Number.isInteger(retry) && retry >= 0 && retry < AUTH_SESSION_RETRY_MAX ? Math.min(8_000, 500 * 2 ** retry) : null; }

const epochAdvanced = (beforeE: number, afterE: number, beforeS: number, afterS: number) =>
  afterE === beforeE + 1 && afterS === beforeS;

export const shouldClearBearerAfterAutoBind = (
  bind: CookieBindResult | null,
  boundBearer: string,
  currentBearer: string | null,
  epochBeforeBind: number,
  epochAfterBind: number,
  syncGenBeforeBind = 0,
  syncGenAfterBind = 0,
): boolean =>
  bind?.kind === "bound" &&
  currentBearer === boundBearer &&
  epochAdvanced(epochBeforeBind, epochAfterBind, syncGenBeforeBind, syncGenAfterBind);

export const shouldCompleteGateBind = (
  bind: CookieBindResult,
  epochBeforeBind: number,
  epochAfterBind: number,
  syncBeforeBind: number,
  syncAfterBind: number,
): boolean => bind.kind === "bound" && epochAdvanced(epochBeforeBind, epochAfterBind, syncBeforeBind, syncAfterBind);

export const shouldCompleteGateVerify = (
  verdict: ApplyTokenResult,
  epochBeforeVerify: number,
  epochAfterVerify: number,
  syncBeforeVerify: number,
  syncAfterVerify: number,
): boolean =>
  verdict.kind === "applied" && epochAdvanced(epochBeforeVerify, epochAfterVerify, syncBeforeVerify, syncAfterVerify);

export function shouldClearAfterLogout(
  logout: DeviceAuthResult<LogoutDeviceResponse> | null,
  tokenBeforeLogout: string | null,
  currentToken: string | null,
  epochBeforeLogout: number,
  epochAfterLogout: number,
  syncBeforeLogout: number,
  syncAfterLogout: number,
): boolean {
  if (logout && !logout.ok && logout.code === "stale") return false;
  const expectedEpoch = logout?.ok ? epochBeforeLogout + 1 : epochBeforeLogout;
  return currentToken === tokenBeforeLogout && epochAfterLogout === expectedEpoch && syncAfterLogout === syncBeforeLogout;
}

export function createSignOutCoordinator(deps: SignOutCoordinatorDeps): {
  runSignOut: (options?: { revokeCurrent?: boolean }) => Promise<SignOutResult>;
} {
  interface InFlightSignOut {
    promise: Promise<SignOutResult>;
    token: string | null;
    epoch: number;
    sync: number;
    revokeCurrent: boolean;
    controller: AbortController;
    supersededBy: Promise<SignOutResult> | null;
  }
  let inFlight: InFlightSignOut | null = null;
  let pendingActive = false;
  const setPending = (next: boolean) => {
    if (pendingActive !== next) {
      pendingActive = next;
      deps.onPendingChange?.(next);
    }
  };

  return {
    runSignOut(options) {
      const revokeCurrent = Boolean(options?.revokeCurrent);
      const tokenBefore = deps.getToken();
      const epochBefore = deps.getEpoch();
      const syncBefore = deps.getSync();
      const authSyncBefore = deps.getAuthSync?.() ?? 0;
      const existing = inFlight;
      const sameCtx =
        existing !== null &&
        existing.token === tokenBefore &&
        existing.epoch === epochBefore &&
        existing.sync === syncBefore;
      if (sameCtx && (!revokeCurrent || existing.revokeCurrent)) return existing.promise;
      const upgrading = sameCtx && !existing.revokeCurrent && revokeCurrent ? existing : null;

      let resolvePromise!: (result: SignOutResult) => void;
      const promise = new Promise<SignOutResult>((resolve) => {
        resolvePromise = resolve;
      });
      const controller = new AbortController();
      const entry: InFlightSignOut = {
        promise,
        token: tokenBefore,
        epoch: epochBefore,
        sync: syncBefore,
        revokeCurrent,
        controller,
        supersededBy: null,
      };
      inFlight = entry;
      setPending(true);
      if (upgrading) {
        upgrading.supersededBy = promise;
        upgrading.controller.abort();
      }

      let settled = false;
      const finish = (result: SignOutResult): SignOutResult => {
        if (settled) return result;
        settled = true;
        if (inFlight === entry) {
          inFlight = null;
          setPending(false);
        }
        if (entry.supersededBy) {
          void entry.supersededBy.then(resolvePromise);
          return result;
        }
        resolvePromise(result);
        return result;
      };
      const isSupersededOrStale = () =>
        controller.signal.aborted || entry.supersededBy !== null || !deps.isAppMounted();
      const completeLocalClear = (problem: string | null, res: SignOutResult) => {
        if (!deps.clearTokenForSignOut() || isSupersededOrStale()) return finish({ kind: "stale" });
        deps.invalidatePendingOps();
        deps.onSignedOut({ problem });
        return finish(res);
      };

      let logoutPromise: Promise<DeviceAuthResult<LogoutDeviceResponse> | null>;
      try {
        deps.invalidatePendingOps();
        if (!revokeCurrent) deps.stopLive();
        if (
          isSupersededOrStale() ||
          deps.getToken() !== tokenBefore ||
          deps.getEpoch() !== epochBefore ||
          deps.getSync() !== syncBefore
        ) {
          finish({ kind: "stale" });
          return promise;
        }
        logoutPromise = Promise.resolve(deps.logout({ revoke_current: revokeCurrent }, controller.signal)).catch(() => null);
      } catch {
        finish({ kind: "stale" });
        return promise;
      }

      void logoutPromise
        .then((logoutRes) => {
          if (
            isSupersededOrStale() ||
            !shouldClearAfterLogout(
              logoutRes,
              tokenBefore,
              deps.getToken(),
              epochBefore,
              deps.getEpoch(),
              syncBefore,
              deps.getSync(),
            )
          ) {
            return finish({ kind: "stale" });
          }
          if (revokeCurrent && !(logoutRes?.ok && logoutRes.data.revoked)) {
            const droppedToGate = deps.getAuthSync !== undefined && deps.getAuthSync() !== authSyncBefore;
            if (!(Boolean(logoutRes?.ok) || upgrading !== null || droppedToGate)) {
              const message =
                logoutRes && !logoutRes.ok && logoutRes.message
                  ? logoutRes.message
                  : tr(
                      getLocale(),
                      "无法吊销当前设备，请重试或改为普通退出登录。",
                      "Could not revoke this device; try again or use plain sign out.",
                    );
              return finish({ kind: "revoke_failed", signedOut: false, message });
            }
            const warning = tr(
              getLocale(),
              "此浏览器已退出登录，但服务端未能吊销该记住的设备凭据；请重新登录后在「设备与访问」中手动吊销。",
              "Signed out of this browser, but the remembered device credential was not revoked on the server. Sign in again and revoke it under Devices & access.",
            );
            return completeLocalClear(warning, { kind: "revoke_failed", signedOut: true, message: warning });
          }
          return completeLocalClear(null, {
            kind: "signed_out",
            revoked: Boolean(logoutRes?.ok && logoutRes.data.revoked),
          });
        })
        .catch(() => finish({ kind: "stale" }));

      return promise;
    },
  };
}

export const normalizeDeviceRecord = (raw: unknown): DeviceTokenRecord | null =>
  tryParse((v, p) => {
    const rec = readDevice(v, p);
    const o = v as Record<string, unknown>;
    return typeof o.is_current === "boolean" ? { ...rec, is_current: o.is_current } : rec;
  }, raw);

export const normalizeAuthSession = (raw: unknown): AuthSessionInfo | null => tryParse(readAuthSession, raw);

export const normalizeBindDeviceResponse = (raw: unknown): BindDeviceResponse | null =>
  tryParse((v, p) => {
    const r = S.reader(v, p);
    const device = normalizeDeviceRecord(r.o.device);
    if (!device) throw new Error("invalid device");
    const token = r.o.token === undefined ? undefined : r.str("token");
    return { device, ...(token ? { token } : {}), reused: r.bool("reused"), cookie_bound: r.bool("cookie_bound") };
  }, raw);

export const normalizeDeviceListResponse = (raw: unknown): DeviceTokenRecord[] | null =>
  tryParse((v, p) => {
    const r = S.reader(v, p);
    return r.arr("devices", (item) => {
      const rec = normalizeDeviceRecord(item);
      if (!rec) throw new Error("invalid device");
      return rec;
    });
  }, raw);

async function readJsonSafe(response: Response): Promise<unknown> {
  const text = await response.text();
  if (!text) return null;
  try {
    return JSON.parse(text) as unknown;
  } catch {
    return null;
  }
}

function errorMessageFromPayload(payload: unknown, status: number): { message: string; code?: string } {
  if (isRecord(payload)) {
    const code = asString(payload.code) ?? undefined;
    const err = asString(payload.error) ?? asString(payload.message);
    if (err) return code ? { message: err, code } : { message: err };
  }
  return { message: status > 0 ? `HTTP ${status}` : "Network error" };
}

const networkErr = (err: unknown): DeviceAuthResult<never> => ({
  ok: false,
  status: 0,
  message: err instanceof Error ? err.message : String(err),
  code: "network_error",
});

async function requestJson<T>(
  fetcher: DeviceAuthFetch,
  url: string,
  init: RequestInit,
  normalize: (raw: unknown) => T | null,
): Promise<DeviceAuthResult<T>> {
  let response: Response;
  let payload: unknown;
  try {
    response = await fetcher(url, { credentials: "same-origin", cache: "no-store", ...init });
    payload = await readJsonSafe(response);
  } catch (err) {
    if (isAbortError(err)) throw err;
    return networkErr(err);
  }
  if (!response.ok) {
    const { message, code } = errorMessageFromPayload(payload, response.status);
    return { ok: false, status: response.status, message, ...(code ? { code } : {}) };
  }
  const parsed = normalize(payload);
  return parsed === null
    ? { ok: false, status: response.status, message: "Unexpected auth server response", code: "invalid_payload" }
    : { ok: true, data: parsed };
}

const JSON_ACCEPT: Record<string, string> = { Accept: "application/json" };
const jsonInit = (method: string, body: unknown, headers: Record<string, string>, signal?: AbortSignal): RequestInit => ({
  method,
  headers: { "Content-Type": "application/json", ...headers },
  body: JSON.stringify(body),
  signal,
});
const unwrapDevice = (raw: unknown) => (isRecord(raw) ? normalizeDeviceRecord(raw.device) : null);

export const fetchAuthSessionWithFetch = (
  fetcher: DeviceAuthFetch,
  headers: Record<string, string> = JSON_ACCEPT,
  signal?: AbortSignal,
): Promise<DeviceAuthResult<AuthSessionInfo>> =>
  requestJson(fetcher, "/api/auth/session", { method: "GET", headers, signal }, normalizeAuthSession);

export const bindDeviceWithFetch = (
  fetcher: DeviceAuthFetch,
  body: BindDeviceRequest,
  headers: Record<string, string> = JSON_ACCEPT,
  signal?: AbortSignal,
): Promise<DeviceAuthResult<BindDeviceResponse>> =>
  requestJson(fetcher, "/api/auth/device/bind", jsonInit("POST", body, headers, signal), normalizeBindDeviceResponse);

export function cookieBindWarning(result: CookieBindResult): string | null {
  if (result.kind !== "cookie_not_kept" || result.left_active === null) return null;
  const { device, left_active: failure } = result;
  const answer = failure.status > 0 ? `HTTP ${failure.status}: ${failure.message}` : failure.message;
  return `device ${device.id} (${device.label}) was made for a cookie this browser did not keep and could not be revoked (${answer}); it is still active, revoke it in the device list`;
}

export async function bindDeviceCookieWithFetch(
  fetcher: DeviceAuthFetch,
  body: DeviceCookieRequest,
  headers: Record<string, string> = JSON_ACCEPT,
  signal?: AbortSignal,
): Promise<CookieBindResult> {
  const bound = await bindDeviceWithFetch(fetcher, { ...body, set_cookie: true }, headers, signal);
  if (!bound.ok) {
    return { kind: "refused", status: bound.status, message: bound.message, ...(bound.code ? { code: bound.code } : {}) };
  }
  const { device, reused, cookie_bound: cookieSet } = bound.data;
  if (cookieSet) {
    const session = await fetchAuthSessionWithFetch(fetcher, JSON_ACCEPT, signal);
    if (session.ok && session.data.cookie_bound && session.data.device?.id === device.id) {
      return { kind: "bound", device };
    }
  }
  if (reused) return { kind: "cookie_not_kept", device, left_active: null };
  const revoked = await revokeDeviceWithFetch(fetcher, device.id, headers, signal);
  return {
    kind: "cookie_not_kept",
    device,
    left_active: revoked.ok ? null : { status: revoked.status, message: revoked.message },
  };
}

export const logoutDeviceWithFetch = (
  fetcher: DeviceAuthFetch,
  body: LogoutDeviceRequest = {},
  headers: Record<string, string> = JSON_ACCEPT,
  signal?: AbortSignal,
): Promise<DeviceAuthResult<LogoutDeviceResponse>> =>
  requestJson(fetcher, "/api/auth/logout", jsonInit("POST", body, headers, signal), (raw) =>
    isRecord(raw) && typeof raw.signed_out === "boolean" && typeof raw.revoked === "boolean"
      ? { signed_out: raw.signed_out, revoked: raw.revoked }
      : null,
  );

export const listDevicesWithFetch = (
  fetcher: DeviceAuthFetch,
  includeRevoked = false,
  headers: Record<string, string> = JSON_ACCEPT,
  signal?: AbortSignal,
): Promise<DeviceAuthResult<DeviceTokenRecord[]>> =>
  requestJson(
    fetcher,
    includeRevoked ? "/api/auth/devices?all=true" : "/api/auth/devices",
    { method: "GET", headers, signal },
    normalizeDeviceListResponse,
  );

export const renameDeviceWithFetch = (
  fetcher: DeviceAuthFetch,
  deviceId: string,
  label: string,
  headers: Record<string, string> = JSON_ACCEPT,
  signal?: AbortSignal,
): Promise<DeviceAuthResult<DeviceTokenRecord>> =>
  requestJson(fetcher, `/api/auth/devices/${encodeURIComponent(deviceId)}`, jsonInit("PATCH", { label }, headers, signal), unwrapDevice);

export const revokeDeviceWithFetch = (
  fetcher: DeviceAuthFetch,
  deviceId: string,
  headers: Record<string, string> = JSON_ACCEPT,
  signal?: AbortSignal,
): Promise<DeviceAuthResult<DeviceTokenRecord>> =>
  requestJson(fetcher, `/api/auth/devices/${encodeURIComponent(deviceId)}/revoke`, jsonInit("POST", {}, headers, signal), unwrapDevice);
