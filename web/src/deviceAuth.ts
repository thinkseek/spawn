import { getLocale, tr } from "./i18n.ts";
import {
  URL_TOKEN_FRAGMENT,
  classifyTokenRole,
  isAbortError,
  serveCredential,
  type ApplyTokenResult,
  type SessionRole,
} from "./token.ts";
import { isRecord, readOptionalTextAny as asString, readOptionalNumber as asFiniteNumber } from "./wire.ts";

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

/** What a browser asks when it binds its own device cookie: `set_cookie` is
 * always on ([`bindDeviceCookieWithFetch`]). */
export type DeviceCookieRequest = Omit<BindDeviceRequest, "set_cookie">;

/** What became of binding this browser's device cookie. Only `bound` means
 * the cookie now signs this browser in, so only then may a saved bearer
 * token be cleared. */
export type CookieBindResult =
  /** The server set the cookie and the browser sent it back. */
  | { kind: "bound"; device: DeviceTokenRecord }
  /** The server set it, the browser did not send it back (cookies blocked,
   * a `Secure` cookie on a plain-http page): the caller's own credential is
   * all this browser has. `left_active` is null when nothing was left
   * behind: the device was the caller's own, or it was minted for this
   * browser and revoked again. */
  | { kind: "cookie_not_kept"; device: DeviceTokenRecord; left_active: RevokeFailure | null }
  | { kind: "refused"; status: number; message: string; code?: string }
  /** Auth state changed (token swap, sign-out, 401, or abort) while the
   * bind was in flight; callers must discard it and never clear the bearer. */
  | { kind: "stale" };

/** Why the device minted for a cookie the browser dropped is still active:
 * the server's answer to revoking it. No one holds that device's secret, and
 * it stays in the device list until it is revoked there. */
export interface RevokeFailure {
  status: number;
  message: string;
}

export interface LogoutDeviceRequest {
  revoke_current?: boolean;
}

export interface LogoutDeviceResponse {
  signed_out: boolean;
  revoked: boolean;
}

export type DeviceAuthFetch = (
  input: string,
  init: RequestInit,
) => Promise<Response>;

export type DeviceAuthResult<T> =
  | { ok: true; data: T }
  | { ok: false; status: number; message: string; code?: string };

const TEN_YEARS_MS = 10 * 365 * 24 * 60 * 60 * 1000;

function asDeviceRole(value: unknown): DeviceRole | null {
  return value === "operator" || value === "viewer" ? value : null;
}

function asPrincipalKind(value: unknown): AuthPrincipalKind | null {
  switch (value) {
    case "local_owner":
    case "admin_token":
    case "device_operator":
    case "device_viewer":
    case "readonly_viewer":
      return value;
    default:
      return null;
  }
}

/** True when `raw` matches the persistent per-device credential shape `sd1.<device_id>.<secret>`. */
export function isDeviceTokenFormat(raw: string | null | undefined): boolean {
  const token = serveCredential(typeof raw === "string" ? raw.trim() : raw);
  if (!token || !token.startsWith("sd1.")) return false;
  const parts = token.split(".");
  return parts.length === 3 && parts[1].length > 0 && parts[2].length > 0;
}

/** Best-effort short human label inferred from a User-Agent string for pairing defaults. */
export function suggestDefaultDeviceLabel(userAgent?: string | null): string {
  const ua = (userAgent ?? "").toLowerCase();
  if (!ua) return "Browser device";
  if (ua.includes("ipad")) return "iPad Browser";
  if (ua.includes("iphone")) return "iPhone Browser";
  if (ua.includes("android")) {
    return ua.includes("mobile") ? "Android Phone" : "Android Tablet";
  }
  if (ua.includes("macintosh") || ua.includes("mac os")) return "Mac Browser";
  if (ua.includes("windows")) return "Windows Browser";
  if (ua.includes("linux")) return "Linux Browser";
  return "Browser device";
}

/** Build a one-tap device onboarding URL at the origin root, the token in
 * its fragment (`/#token=sd1.…`): a fragment is never sent to the server, so
 * the secret is in no access log, proxy log or `Referer`
 * ([`takeUrlToken`] reads it and takes it out of the address). */
export function buildDevicePairingUrl(originHref: string, token: string): string {
  const cleanToken = serveCredential(token);
  if (!cleanToken) {
    throw new Error("Invalid device token");
  }
  const url = new URL(originHref);
  url.pathname = "/";
  url.search = "";
  url.hash = `${URL_TOKEN_FRAGMENT}${encodeURIComponent(cleanToken)}`;
  return url.toString();
}

/** Convert server `GET /api/auth/session` payload into UI `SessionRole`, falling back to token inspection. */
export function sessionRoleFromAuthSession(
  session: AuthSessionInfo | null,
  fallbackToken: string | null,
  nowMs = Date.now(),
): SessionRole {
  if (session) {
    if (session.can_mutate || session.role === "operator") {
      return { kind: "operator" };
    }
    return {
      kind: "viewer",
      expiresAtMs: session.expires_at_ms ?? nowMs + TEN_YEARS_MS,
    };
  }
  return classifyTokenRole(fallbackToken);
}

/** Fail-closed variant for live dashboard shells: only a verified `operator`
 * session grants operator controls, preventing stale operator capabilities
 * across token swaps or when `/api/auth/session` is pending or failing. */
export function sessionRoleForVerifiedSession(
  session: AuthSessionInfo | null,
  fallbackToken: string | null,
  nowMs = Date.now(),
): SessionRole {
  if (session) {
    return sessionRoleFromAuthSession(session, fallbackToken, nowMs);
  }
  const tokenRole = classifyTokenRole(fallbackToken);
  if (tokenRole.kind === "viewer") {
    return tokenRole;
  }
  return {
    kind: "viewer",
    expiresAtMs: nowMs + TEN_YEARS_MS,
  };
}

/** True only when `bindCurrentDeviceCookie` just bound the same bearer token
 * that started the bind and no concurrent auth epoch or auth-sync change
 * intervened (`bindCurrentDeviceCookie` advances auth epoch by 1 on `bound`). */
export function shouldClearBearerAfterAutoBind(
  bind: CookieBindResult | null,
  boundBearer: string,
  currentBearer: string | null,
  epochBeforeBind: number,
  epochAfterBind: number,
  syncGenBeforeBind = 0,
  syncGenAfterBind = 0,
): boolean {
  return (
    bind !== null &&
    bind.kind === "bound" &&
    currentBearer === boundBearer &&
    epochAfterBind === epochBeforeBind + 1 &&
    syncGenAfterBind === syncGenBeforeBind
  );
}

/** True only when a gate cookie bind succeeded and no concurrent auth change
 * landed after `bindDeviceCookieWithToken` advanced the auth epoch by 1. */
export function shouldCompleteGateBind(
  bind: CookieBindResult,
  epochBeforeBind: number,
  epochAfterBind: number,
  syncBeforeBind: number,
  syncAfterBind: number,
): boolean {
  return (
    bind.kind === "bound" &&
    epochAfterBind === epochBeforeBind + 1 &&
    syncAfterBind === syncBeforeBind
  );
}

/** True only when `verifyAndApplyToken` applied the token and no concurrent
 * auth change landed after `setServeToken` advanced the auth epoch by 1. */
export function shouldCompleteGateVerify(
  verdict: ApplyTokenResult,
  epochBeforeVerify: number,
  epochAfterVerify: number,
  syncBeforeVerify: number,
  syncAfterVerify: number,
): boolean {
  return (
    verdict.kind === "applied" &&
    epochAfterVerify === epochBeforeVerify + 1 &&
    syncAfterVerify === syncBeforeVerify
  );
}

/** True only when a sign-out / clear-and-retry logout settled without an
 * intervening credential swap or auth-sync update. */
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

/** App-lifetime single-flight sign-out coordinator shared across sidebar sign-out,
 * modal sign-out, and current-device revocation so closing the drawer never cancels
 * local sign-out completion, concurrent equal-or-weaker actions share one logout,
 * pending plain sign-out upgrades to `revoke_current: true`, and unrevoked
 * revocation attempts fail closed or surface an explicit warning. */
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
      const tokenBeforeLogout = deps.getToken();
      const epochBeforeLogout = deps.getEpoch();
      const syncBeforeLogout = deps.getSync();
      const authSyncBeforeLogout = deps.getAuthSync?.() ?? 0;
      const existing = inFlight;
      if (
        existing !== null &&
        existing.token === tokenBeforeLogout &&
        existing.epoch === epochBeforeLogout &&
        existing.sync === syncBeforeLogout &&
        (!revokeCurrent || existing.revokeCurrent)
      ) {
        return existing.promise;
      }

      const upgrading =
        existing !== null &&
        existing.token === tokenBeforeLogout &&
        existing.epoch === epochBeforeLogout &&
        existing.sync === syncBeforeLogout &&
        !existing.revokeCurrent &&
        revokeCurrent
          ? existing
          : null;
      const wasUpgrade = upgrading !== null;

      let resolvePromise!: (result: SignOutResult) => void;
      const promise = new Promise<SignOutResult>((resolve) => {
        resolvePromise = resolve;
      });
      const controller = new AbortController();
      const entry: InFlightSignOut = {
        promise,
        token: tokenBeforeLogout,
        epoch: epochBeforeLogout,
        sync: syncBeforeLogout,
        revokeCurrent,
        controller,
        supersededBy: null,
      };
      inFlight = entry;
      setPending(true);
      if (upgrading !== null) {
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
        if (entry.supersededBy !== null) {
          void entry.supersededBy.then(resolvePromise);
          return result;
        }
        resolvePromise(result);
        return result;
      };

      const isSupersededOrStale = () =>
        controller.signal.aborted ||
        entry.supersededBy !== null ||
        !deps.isAppMounted();

      let logoutPromise: Promise<DeviceAuthResult<LogoutDeviceResponse> | null>;
      try {
        deps.invalidatePendingOps();
        if (!revokeCurrent) {
          deps.stopLive();
        }
        if (
          isSupersededOrStale() ||
          deps.getToken() !== tokenBeforeLogout ||
          deps.getEpoch() !== epochBeforeLogout ||
          deps.getSync() !== syncBeforeLogout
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
              tokenBeforeLogout,
              deps.getToken(),
              epochBeforeLogout,
              deps.getEpoch(),
              syncBeforeLogout,
              deps.getSync(),
            )
          ) {
            return finish({ kind: "stale" });
          }

          if (revokeCurrent && !(logoutRes?.ok && logoutRes.data.revoked)) {
            const droppedToGateDuringLogout =
              deps.getAuthSync !== undefined &&
              deps.getAuthSync() !== authSyncBeforeLogout;
            const cookieMayHaveCleared =
              Boolean(logoutRes?.ok) || wasUpgrade || droppedToGateDuringLogout;
            if (!cookieMayHaveCleared) {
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

            if (!deps.clearTokenForSignOut() || isSupersededOrStale()) {
              return finish({ kind: "stale" });
            }
            const warning = tr(
              getLocale(),
              "此浏览器已退出登录，但服务端未能吊销该记住的设备凭据；请重新登录后在「设备与访问」中手动吊销。",
              "Signed out of this browser, but the remembered device credential was not revoked on the server. Sign in again and revoke it under Devices & access.",
            );
            deps.invalidatePendingOps();
            deps.onSignedOut({ problem: warning });
            return finish({ kind: "revoke_failed", signedOut: true, message: warning });
          }

          if (!deps.clearTokenForSignOut() || isSupersededOrStale()) {
            return finish({ kind: "stale" });
          }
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

export function normalizeDeviceRecord(raw: unknown): DeviceTokenRecord | null {
  if (!isRecord(raw)) return null;
  const id = asString(raw.id);
  const label = asString(raw.label);
  const role = asDeviceRole(raw.role);
  const createdAtMs = asFiniteNumber(raw.created_at_ms);
  const lastSeenAtMs = asFiniteNumber(raw.last_seen_at_ms);
  if (!id || label === null || !role || createdAtMs === null || lastSeenAtMs === null) {
    return null;
  }
  const userAgent = raw.user_agent === null ? null : asString(raw.user_agent);
  if (raw.user_agent !== undefined && raw.user_agent !== null && userAgent === null) {
    return null;
  }
  const revokedAtMs =
    raw.revoked_at_ms === null || raw.revoked_at_ms === undefined
      ? null
      : asFiniteNumber(raw.revoked_at_ms);
  if (raw.revoked_at_ms !== undefined && raw.revoked_at_ms !== null && revokedAtMs === null) {
    return null;
  }
  const out: DeviceTokenRecord = {
    id,
    label,
    role,
    user_agent: userAgent,
    created_at_ms: createdAtMs,
    last_seen_at_ms: lastSeenAtMs,
    revoked_at_ms: revokedAtMs,
  };
  if (typeof raw.is_current === "boolean") {
    out.is_current = raw.is_current;
  }
  return out;
}

export function normalizeAuthSession(raw: unknown): AuthSessionInfo | null {
  if (!isRecord(raw)) return null;
  const authenticated = typeof raw.authenticated === "boolean" ? raw.authenticated : null;
  const principal = asPrincipalKind(raw.principal);
  const role = asDeviceRole(raw.role);
  const canMutate = typeof raw.can_mutate === "boolean" ? raw.can_mutate : null;
  const persistent = typeof raw.persistent === "boolean" ? raw.persistent : null;
  const cookieBound = typeof raw.cookie_bound === "boolean" ? raw.cookie_bound : null;
  if (
    authenticated === null ||
    !principal ||
    !role ||
    canMutate === null ||
    persistent === null ||
    cookieBound === null
  ) {
    return null;
  }
  const expiresAtMs =
    raw.expires_at_ms === null || raw.expires_at_ms === undefined
      ? null
      : asFiniteNumber(raw.expires_at_ms);
  if (raw.expires_at_ms !== undefined && raw.expires_at_ms !== null && expiresAtMs === null) {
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
    expires_at_ms: expiresAtMs,
    cookie_bound: cookieBound,
    device,
  };
}

export function normalizeBindDeviceResponse(raw: unknown): BindDeviceResponse | null {
  if (!isRecord(raw)) return null;
  const device = normalizeDeviceRecord(raw.device);
  const reused = typeof raw.reused === "boolean" ? raw.reused : null;
  const cookieBound = typeof raw.cookie_bound === "boolean" ? raw.cookie_bound : null;
  if (!device || reused === null || cookieBound === null) return null;
  const token = raw.token === undefined ? undefined : asString(raw.token);
  if (raw.token !== undefined && token === null) return null;
  return {
    device,
    ...(token ? { token } : {}),
    reused,
    cookie_bound: cookieBound,
  };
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

function errorMessageFromPayload(payload: unknown, status: number): { message: string; code?: string } {
  if (isRecord(payload)) {
    const code = asString(payload.code) ?? undefined;
    const err = asString(payload.error) ?? asString(payload.message);
    if (err) {
      return code ? { message: err, code } : { message: err };
    }
  }
  return { message: status > 0 ? `HTTP ${status}` : "Network error" };
}

async function requestJson<T>(
  fetcher: DeviceAuthFetch,
  url: string,
  init: RequestInit,
  normalize: (raw: unknown) => T | null,
): Promise<DeviceAuthResult<T>> {
  let response: Response;
  try {
    response = await fetcher(url, {
      credentials: "same-origin",
      cache: "no-store",
      ...init,
    });
  } catch (err) {
    if (isAbortError(err)) throw err;
    return {
      ok: false,
      status: 0,
      message: err instanceof Error ? err.message : String(err),
      code: "network_error",
    };
  }

  let payload: unknown;
  try {
    payload = await readJsonSafe(response);
  } catch (err) {
    if (isAbortError(err)) throw err;
    return {
      ok: false,
      status: 0,
      message: err instanceof Error ? err.message : String(err),
      code: "network_error",
    };
  }
  if (!response.ok) {
    const { message, code } = errorMessageFromPayload(payload, response.status);
    return { ok: false, status: response.status, message, ...(code ? { code } : {}) };
  }

  const parsed = normalize(payload);
  if (parsed === null) {
    return {
      ok: false,
      status: response.status,
      message: "Unexpected auth server response",
      code: "invalid_payload",
    };
  }
  return { ok: true, data: parsed };
}

export function fetchAuthSessionWithFetch(
  fetcher: DeviceAuthFetch,
  headers: Record<string, string> = { Accept: "application/json" },
  signal?: AbortSignal,
): Promise<DeviceAuthResult<AuthSessionInfo>> {
  return requestJson(
    fetcher,
    "/api/auth/session",
    { method: "GET", headers, signal },
    normalizeAuthSession,
  );
}

export function bindDeviceWithFetch(
  fetcher: DeviceAuthFetch,
  body: BindDeviceRequest,
  headers: Record<string, string> = { Accept: "application/json" },
  signal?: AbortSignal,
): Promise<DeviceAuthResult<BindDeviceResponse>> {
  return requestJson(
    fetcher,
    "/api/auth/device/bind",
    {
      method: "POST",
      headers: { "Content-Type": "application/json", ...headers },
      body: JSON.stringify(body),
      signal,
    },
    normalizeBindDeviceResponse,
  );
}

/** The warning for a device left active by a cookie bind that did not hold,
 * or null when there is none to give. It names the device and the server's
 * answer, and no credential: the device's secret was only ever in the
 * cookie. */
export function cookieBindWarning(result: CookieBindResult): string | null {
  if (result.kind !== "cookie_not_kept" || result.left_active === null) return null;
  const { device, left_active: failure } = result;
  const answer = failure.status > 0 ? `HTTP ${failure.status}: ${failure.message}` : failure.message;
  return `device ${device.id} (${device.label}) was made for a cookie this browser did not keep and could not be revoked (${answer}); it is still active, revoke it in the device list`;
}

/** Whether the browser sends the device cookie of `deviceId` back: the
 * session read with no `Authorization` header answers as that device, by
 * its cookie. */
async function deviceCookieIsSent(
  fetcher: DeviceAuthFetch,
  deviceId: string,
  signal?: AbortSignal,
): Promise<boolean> {
  const session = await fetchAuthSessionWithFetch(fetcher, { Accept: "application/json" }, signal);
  return session.ok && session.data.cookie_bound && session.data.device?.id === deviceId;
}

/** Bind this browser's device cookie as the caller (`headers` carry its
 * credential), and check the browser keeps it before saying so.
 *
 * The server's `cookie_bound` says only that it sent `Set-Cookie`. A browser
 * that blocks cookies drops it, and a page that then cleared its saved token
 * would be signed out, bind again on the next sign-in and leave one more
 * device behind each time. So the cookie is read back first
 * ([`deviceCookieIsSent`]). When it is not sent, a device minted for this
 * browser is held by no one (its secret was in that cookie alone) and is
 * revoked at once as the caller; a device the caller already was
 * (`reused`) is the caller's own credential and stays. A revoke that fails
 * is reported (`left_active`), never dropped: the caller's saved token
 * stays either way. */
export async function bindDeviceCookieWithFetch(
  fetcher: DeviceAuthFetch,
  body: DeviceCookieRequest,
  headers: Record<string, string> = { Accept: "application/json" },
  signal?: AbortSignal,
): Promise<CookieBindResult> {
  const bound = await bindDeviceWithFetch(fetcher, { ...body, set_cookie: true }, headers, signal);
  if (!bound.ok) {
    const { status, message, code } = bound;
    return { kind: "refused", status, message, ...(code ? { code } : {}) };
  }
  const { device, reused, cookie_bound: cookieSet } = bound.data;
  if (cookieSet && (await deviceCookieIsSent(fetcher, device.id, signal))) {
    return { kind: "bound", device };
  }
  if (reused) return { kind: "cookie_not_kept", device, left_active: null };
  const revoked = await revokeDeviceWithFetch(fetcher, device.id, headers, signal);
  return {
    kind: "cookie_not_kept",
    device,
    left_active: revoked.ok ? null : { status: revoked.status, message: revoked.message },
  };
}

export function logoutDeviceWithFetch(
  fetcher: DeviceAuthFetch,
  body: LogoutDeviceRequest = {},
  headers: Record<string, string> = { Accept: "application/json" },
  signal?: AbortSignal,
): Promise<DeviceAuthResult<LogoutDeviceResponse>> {
  return requestJson(
    fetcher,
    "/api/auth/logout",
    {
      method: "POST",
      headers: { "Content-Type": "application/json", ...headers },
      body: JSON.stringify(body),
      signal,
    },
    (raw) => {
      if (!isRecord(raw)) return null;
      if (typeof raw.signed_out !== "boolean" || typeof raw.revoked !== "boolean") return null;
      return { signed_out: raw.signed_out, revoked: raw.revoked };
    },
  );
}

export function listDevicesWithFetch(
  fetcher: DeviceAuthFetch,
  includeRevoked = false,
  headers: Record<string, string> = { Accept: "application/json" },
  signal?: AbortSignal,
): Promise<DeviceAuthResult<DeviceTokenRecord[]>> {
  const url = includeRevoked ? "/api/auth/devices?all=true" : "/api/auth/devices";
  return requestJson(
    fetcher,
    url,
    { method: "GET", headers, signal },
    normalizeDeviceListResponse,
  );
}

export function renameDeviceWithFetch(
  fetcher: DeviceAuthFetch,
  deviceId: string,
  label: string,
  headers: Record<string, string> = { Accept: "application/json" },
  signal?: AbortSignal,
): Promise<DeviceAuthResult<DeviceTokenRecord>> {
  return requestJson(
    fetcher,
    `/api/auth/devices/${encodeURIComponent(deviceId)}`,
    {
      method: "PATCH",
      headers: { "Content-Type": "application/json", ...headers },
      body: JSON.stringify({ label }),
      signal,
    },
    (raw) => (isRecord(raw) ? normalizeDeviceRecord(raw.device) : null),
  );
}

export function revokeDeviceWithFetch(
  fetcher: DeviceAuthFetch,
  deviceId: string,
  headers: Record<string, string> = { Accept: "application/json" },
  signal?: AbortSignal,
): Promise<DeviceAuthResult<DeviceTokenRecord>> {
  return requestJson(
    fetcher,
    `/api/auth/devices/${encodeURIComponent(deviceId)}/revoke`,
    {
      method: "POST",
      headers: { "Content-Type": "application/json", ...headers },
      body: JSON.stringify({}),
      signal,
    },
    (raw) => (isRecord(raw) ? normalizeDeviceRecord(raw.device) : null),
  );
}