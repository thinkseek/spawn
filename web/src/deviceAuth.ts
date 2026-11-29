import { classifyTokenRole, serveCredential, type SessionRole } from "./token.ts";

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

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function asString(value: unknown): string | null {
  return typeof value === "string" ? value : null;
}

function asFiniteNumber(value: unknown): number | null {
  return typeof value === "number" && Number.isFinite(value) ? value : null;
}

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

/** Build a one-tap device onboarding URL anchored at the origin root with `?token=...`. */
export function buildDevicePairingUrl(originHref: string, token: string): string {
  const cleanToken = serveCredential(token);
  if (!cleanToken) {
    throw new Error("Invalid device token");
  }
  const url = new URL(originHref);
  url.pathname = "/";
  url.search = `?token=${encodeURIComponent(cleanToken)}`;
  url.hash = "";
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
    if (err instanceof Error && err.name === "AbortError") throw err;
    return {
      ok: false,
      status: 0,
      message: err instanceof Error ? err.message : String(err),
      code: "network_error",
    };
  }

  const payload = await readJsonSafe(response);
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
