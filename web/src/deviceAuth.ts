import { getLocale, tr } from "./i18n.ts";
import {
  URL_TOKEN_FRAGMENT,
  classifyTokenRole,
  isAbortError,
  serveCredential,
  type ApplyTokenResult,
  type SessionRole,
} from "./token.ts";
import {
  isRecord,
  readOptionalTextAny as asString,
  readOptionalNumber as asFiniteNumber,
} from "./wire.ts";

export type DeviceRole = "operator" | "viewer";
export type AuthPrincipalKind =
  | "local_owner"
  | "admin_token"
  | "device_operator"
  | "device_viewer"
  | "readonly_viewer";

export interface AuthDeviceSummary {
  id: string;
  label: string;
  role: DeviceRole;
}
export interface AuthSessionInfo {
  authenticated: boolean;
  principal: AuthPrincipalKind;
  role: DeviceRole;
  can_mutate: boolean;
  persistent: boolean;
  expires_at_ms: number | null;
  cookie_bound: boolean;
  device: AuthDeviceSummary | null;
}

export interface DeviceTokenRecord {
  id: string;
  label: string;
  role: DeviceRole;
  user_agent: string | null;
  created_at_ms: number;
  last_seen_at_ms: number;
  revoked_at_ms: number | null;
  is_current?: boolean;
}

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
  logout: (
    body: LogoutDeviceRequest,
    signal?: AbortSignal,
  ) => Promise<DeviceAuthResult<LogoutDeviceResponse>>;
  clearTokenForSignOut: () => boolean;
  onSignedOut: (detail: { problem: string | null }) => void;
  onPendingChange?: (pending: boolean) => void;
}

const TEN_YEARS_MS = 10 * 365 * 24 * 60 * 60 * 1000;
const PRINCIPALS = new Set<AuthPrincipalKind>([
  "local_owner",
  "admin_token",
  "device_operator",
  "device_viewer",
  "readonly_viewer",
]);
const asDeviceRole = (v: unknown): DeviceRole | null =>
  v === "operator" || v === "viewer" ? v : null;
const asPrincipalKind = (v: unknown): AuthPrincipalKind | null =>
  typeof v === "string" && PRINCIPALS.has(v as AuthPrincipalKind) ? (v as AuthPrincipalKind) : null;
const asBool = (v: unknown): boolean | null => (typeof v === "boolean" ? v : null);

export function isDeviceTokenFormat(raw: string | null | undefined): boolean {
  const token = serveCredential(typeof raw === "string" ? raw.trim() : raw);
  if (!token || !token.startsWith("sd1.")) return false;
  const parts = token.split(".");
  return parts.length === 3 && parts[1].length > 0 && parts[2].length > 0;
}

export function suggestDefaultDeviceLabel(userAgent?: string | null): string {
  const ua = (userAgent ?? "").toLowerCase();
  if (!ua) return "Browser device";
  if (ua.includes("ipad")) return "iPad Browser";
  if (ua.includes("iphone")) return "iPhone Browser";
  if (ua.includes("android")) return ua.includes("mobile") ? "Android Phone" : "Android Tablet";
  if (ua.includes("macintosh") || ua.includes("mac os")) return "Mac Browser";
  if (ua.includes("windows")) return "Windows Browser";
  if (ua.includes("linux")) return "Linux Browser";
  return "Browser device";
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
  return tokenRole.kind === "viewer"
    ? tokenRole
    : { kind: "viewer", expiresAtMs: nowMs + TEN_YEARS_MS };
}

export const shouldClearBearerAfterAutoBind = (
  bind: CookieBindResult | null,
  boundBearer: string,
  currentBearer: string | null,
  epochBeforeBind: number,
  epochAfterBind: number,
  syncGenBeforeBind = 0,
  syncGenAfterBind = 0,
): boolean =>
  bind !== null &&
  bind.kind === "bound" &&
  currentBearer === boundBearer &&
  epochAfterBind === epochBeforeBind + 1 &&
  syncGenAfterBind === syncGenBeforeBind;

export const shouldCompleteGateBind = (
  bind: CookieBindResult,
  epochBeforeBind: number,
  epochAfterBind: number,
  syncBeforeBind: number,
  syncAfterBind: number,
): boolean =>
  bind.kind === "bound" &&
  epochAfterBind === epochBeforeBind + 1 &&
  syncAfterBind === syncBeforeBind;

export const shouldCompleteGateVerify = (
  verdict: ApplyTokenResult,
  epochBeforeVerify: number,
  epochAfterVerify: number,
  syncBeforeVerify: number,
  syncAfterVerify: number,
): boolean =>
  verdict.kind === "applied" &&
  epochAfterVerify === epochBeforeVerify + 1 &&
  syncAfterVerify === syncBeforeVerify;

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
  return (
    currentToken === tokenBeforeLogout &&
    epochAfterLogout === expectedEpoch &&
    syncAfterLogout === syncBeforeLogout
  );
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
      const wasUpgrade = upgrading !== null;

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
        logoutPromise = Promise.resolve(
          deps.logout({ revoke_current: revokeCurrent }, controller.signal),
        ).catch(() => null);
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
            const droppedToGate =
              deps.getAuthSync !== undefined && deps.getAuthSync() !== authSyncBefore;
            if (!(Boolean(logoutRes?.ok) || wasUpgrade || droppedToGate)) {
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
            if (!deps.clearTokenForSignOut() || isSupersededOrStale())
              return finish({ kind: "stale" });
            const warning = tr(
              getLocale(),
              "此浏览器已退出登录，但服务端未能吊销该记住的设备凭据；请重新登录后在「设备与访问」中手动吊销。",
              "Signed out of this browser, but the remembered device credential was not revoked on the server. Sign in again and revoke it under Devices & access.",
            );
            deps.invalidatePendingOps();
            deps.onSignedOut({ problem: warning });
            return finish({ kind: "revoke_failed", signedOut: true, message: warning });
          }
          if (!deps.clearTokenForSignOut() || isSupersededOrStale())
            return finish({ kind: "stale" });
          deps.invalidatePendingOps();
          deps.onSignedOut({ problem: null });
          return finish({
            kind: "signed_out",
            revoked: Boolean(logoutRes?.ok && logoutRes.data.revoked),
          });
        })
        .catch(() => finish({ kind: "stale" }));

      return promise;
    },
  };
}

const optionalTyped = <T>(
  raw: unknown,
  parse: (v: unknown) => T | null,
): { ok: true; value: T | null } | { ok: false } => {
  if (raw === undefined || raw === null) return { ok: true, value: null };
  const parsed = parse(raw);
  return parsed === null ? { ok: false } : { ok: true, value: parsed };
};

export function normalizeDeviceRecord(raw: unknown): DeviceTokenRecord | null {
  if (!isRecord(raw)) return null;
  const id = asString(raw.id);
  const label = asString(raw.label);
  const role = asDeviceRole(raw.role);
  const createdAtMs = asFiniteNumber(raw.created_at_ms);
  const lastSeenAtMs = asFiniteNumber(raw.last_seen_at_ms);
  const ua = optionalTyped(raw.user_agent, asString);
  const revokedAt = optionalTyped(raw.revoked_at_ms, asFiniteNumber);
  if (
    !id ||
    label === null ||
    !role ||
    createdAtMs === null ||
    lastSeenAtMs === null ||
    !ua.ok ||
    !revokedAt.ok
  )
    return null;
  return {
    id,
    label,
    role,
    user_agent: ua.value,
    created_at_ms: createdAtMs,
    last_seen_at_ms: lastSeenAtMs,
    revoked_at_ms: revokedAt.value,
    ...(typeof raw.is_current === "boolean" ? { is_current: raw.is_current } : {}),
  };
}

export function normalizeAuthSession(raw: unknown): AuthSessionInfo | null {
  if (!isRecord(raw)) return null;
  const authenticated = asBool(raw.authenticated);
  const principal = asPrincipalKind(raw.principal);
  const role = asDeviceRole(raw.role);
  const canMutate = asBool(raw.can_mutate);
  const persistent = asBool(raw.persistent);
  const cookieBound = asBool(raw.cookie_bound);
  const expiresAt = optionalTyped(raw.expires_at_ms, asFiniteNumber);
  if (
    authenticated === null ||
    !principal ||
    !role ||
    canMutate === null ||
    persistent === null ||
    cookieBound === null ||
    !expiresAt.ok
  ) {
    return null;
  }
  let device: AuthDeviceSummary | null = null;
  if (raw.device !== null && raw.device !== undefined) {
    if (!isRecord(raw.device)) return null;
    const id = asString(raw.device.id);
    const label = asString(raw.device.label);
    const devRole = asDeviceRole(raw.device.role);
    if (!id || label === null || !devRole) return null;
    device = { id, label, role: devRole };
  }
  return {
    authenticated,
    principal,
    role,
    can_mutate: canMutate,
    persistent,
    expires_at_ms: expiresAt.value,
    cookie_bound: cookieBound,
    device,
  };
}

export function normalizeBindDeviceResponse(raw: unknown): BindDeviceResponse | null {
  if (!isRecord(raw)) return null;
  const device = normalizeDeviceRecord(raw.device);
  const reused = asBool(raw.reused);
  const cookieBound = asBool(raw.cookie_bound);
  if (!device || reused === null || cookieBound === null) return null;
  const token = raw.token === undefined ? undefined : asString(raw.token);
  if (raw.token !== undefined && token === null) return null;
  return { device, ...(token ? { token } : {}), reused, cookie_bound: cookieBound };
}

export function normalizeDeviceListResponse(raw: unknown): DeviceTokenRecord[] | null {
  if (!isRecord(raw) || !Array.isArray(raw.devices)) return null;
  const out: DeviceTokenRecord[] = [];
  for (const item of raw.devices) {
    const rec = normalizeDeviceRecord(item);
    if (!rec) return null;
    out.push(rec);
  }
  return out;
}

async function readJsonSafe(response: Response): Promise<unknown> {
  const text = await response.text();
  if (!text) return null;
  try {
    return JSON.parse(text) as unknown;
  } catch {
    return null;
  }
}

function errorMessageFromPayload(
  payload: unknown,
  status: number,
): { message: string; code?: string } {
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
  try {
    response = await fetcher(url, { credentials: "same-origin", cache: "no-store", ...init });
  } catch (err) {
    if (isAbortError(err)) throw err;
    return networkErr(err);
  }
  let payload: unknown;
  try {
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
    ? {
        ok: false,
        status: response.status,
        message: "Unexpected auth server response",
        code: "invalid_payload",
      }
    : { ok: true, data: parsed };
}

const JSON_ACCEPT: Record<string, string> = { Accept: "application/json" };
const jsonInit = (
  method: string,
  body: unknown,
  headers: Record<string, string>,
  signal?: AbortSignal,
): RequestInit => ({
  method,
  headers: { "Content-Type": "application/json", ...headers },
  body: JSON.stringify(body),
  signal,
});

export const fetchAuthSessionWithFetch = (
  fetcher: DeviceAuthFetch,
  headers: Record<string, string> = JSON_ACCEPT,
  signal?: AbortSignal,
): Promise<DeviceAuthResult<AuthSessionInfo>> =>
  requestJson(
    fetcher,
    "/api/auth/session",
    { method: "GET", headers, signal },
    normalizeAuthSession,
  );

export const bindDeviceWithFetch = (
  fetcher: DeviceAuthFetch,
  body: BindDeviceRequest,
  headers: Record<string, string> = JSON_ACCEPT,
  signal?: AbortSignal,
): Promise<DeviceAuthResult<BindDeviceResponse>> =>
  requestJson(
    fetcher,
    "/api/auth/device/bind",
    jsonInit("POST", body, headers, signal),
    normalizeBindDeviceResponse,
  );

export function cookieBindWarning(result: CookieBindResult): string | null {
  if (result.kind !== "cookie_not_kept" || result.left_active === null) return null;
  const { device, left_active: failure } = result;
  const answer =
    failure.status > 0 ? `HTTP ${failure.status}: ${failure.message}` : failure.message;
  return `device ${device.id} (${device.label}) was made for a cookie this browser did not keep and could not be revoked (${answer}); it is still active, revoke it in the device list`;
}

async function deviceCookieIsSent(
  fetcher: DeviceAuthFetch,
  deviceId: string,
  signal?: AbortSignal,
): Promise<boolean> {
  const session = await fetchAuthSessionWithFetch(fetcher, JSON_ACCEPT, signal);
  return session.ok && session.data.cookie_bound && session.data.device?.id === deviceId;
}

export async function bindDeviceCookieWithFetch(
  fetcher: DeviceAuthFetch,
  body: DeviceCookieRequest,
  headers: Record<string, string> = JSON_ACCEPT,
  signal?: AbortSignal,
): Promise<CookieBindResult> {
  const bound = await bindDeviceWithFetch(fetcher, { ...body, set_cookie: true }, headers, signal);
  if (!bound.ok)
    return {
      kind: "refused",
      status: bound.status,
      message: bound.message,
      ...(bound.code ? { code: bound.code } : {}),
    };
  const { device, reused, cookie_bound: cookieSet } = bound.data;
  if (cookieSet && (await deviceCookieIsSent(fetcher, device.id, signal)))
    return { kind: "bound", device };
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

const unwrapDevice = (raw: unknown) => (isRecord(raw) ? normalizeDeviceRecord(raw.device) : null);

export const renameDeviceWithFetch = (
  fetcher: DeviceAuthFetch,
  deviceId: string,
  label: string,
  headers: Record<string, string> = JSON_ACCEPT,
  signal?: AbortSignal,
): Promise<DeviceAuthResult<DeviceTokenRecord>> =>
  requestJson(
    fetcher,
    `/api/auth/devices/${encodeURIComponent(deviceId)}`,
    jsonInit("PATCH", { label }, headers, signal),
    unwrapDevice,
  );

export const revokeDeviceWithFetch = (
  fetcher: DeviceAuthFetch,
  deviceId: string,
  headers: Record<string, string> = JSON_ACCEPT,
  signal?: AbortSignal,
): Promise<DeviceAuthResult<DeviceTokenRecord>> =>
  requestJson(
    fetcher,
    `/api/auth/devices/${encodeURIComponent(deviceId)}/revoke`,
    jsonInit("POST", {}, headers, signal),
    unwrapDevice,
  );
