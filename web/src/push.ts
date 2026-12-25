// Browser Web Push registration and terminal-card wire helpers.
// Registration reuses the existing same-origin session/Bearer auth and the
// mandatory idempotency key; no unauthenticated action URL is introduced.
import { apiHeaders, postJson as postJsonRaw, sameOriginFetch } from "./api.ts";
import { newKey } from "./input.ts";
import type { Locale } from "./i18n.ts";

export type TerminalStatus = "delivered" | "failed" | "needs_decision";
export interface PushCard {
  title: string;
  status: TerminalStatus;
  cost_micro_usd: number | null;
  link: string;
  session_id?: string | null;
}

export function normalizeCard(raw: unknown): PushCard | null {
  if (typeof raw !== "object" || raw === null) return null;
  const r = raw as Record<string, unknown>;
  const status = r.status;
  if (status !== "delivered" && status !== "failed" && status !== "needs_decision") return null;
  const title = typeof r.title === "string" ? r.title.slice(0, 120) : "Spawn";
  const link = typeof r.link === "string" && r.link.startsWith("/#/") ? r.link : "/#/missions";
  const cost = typeof r.cost_micro_usd === "number" && Number.isFinite(r.cost_micro_usd) ? r.cost_micro_usd : null;
  const session_id = typeof r.session_id === "string" ? r.session_id : null;
  return { title, status, cost_micro_usd: cost, link, session_id };
}

export function cardFromHash(hash: string): PushCard | null {
  const marker = "#/push?";
  const at = hash.indexOf(marker);
  if (at < 0) return null;
  const params = new URLSearchParams(hash.slice(at + marker.length));
  const encoded = params.get("p");
  if (!encoded) return null;
  try {
    return normalizeCard(JSON.parse(decodeURIComponent(encoded)));
  } catch { return null; }
}

export function formatCost(micros: number | null, locale: Locale): string {
  if (micros === null) return locale === "zh" ? "成本未知" : "cost n/a";
  return locale === "zh"
    ? `成本 $${(micros / 1_000_000).toFixed(4)}`
    : `cost $${(micros / 1_000_000).toFixed(4)}`;
}

function b64ToBytes(value: string): Uint8Array {
  const b64 = value.replace(/-/g, "+").replace(/_/g, "/");
  const padded = b64 + "=".repeat((4 - (b64.length % 4)) % 4);
  return Uint8Array.from(atob(padded), (c) => c.charCodeAt(0));
}

async function postJson(url: string, body: Record<string, unknown>): Promise<number> {
  const { status } = await postJsonRaw(url, body, undefined, { "Idempotency-Key": newKey() });
  if (status === null) throw new Error("push request failed");
  return status;
}

export async function fetchPushConfig(signal?: AbortSignal): Promise<{enabled: boolean; vapid_public_key: string | null; subscriptions: number} | null> {
  const response = await sameOriginFetch("/api/push/config", { headers: apiHeaders(), signal });
  if (!response.ok) return null;
  const raw = await response.json();
  return {
    enabled: Boolean(raw?.enabled),
    vapid_public_key: typeof raw?.vapid_public_key === "string" ? raw.vapid_public_key : null,
    subscriptions: Number(raw?.subscriptions ?? 0),
  };
}

export async function setPushEnabled(enabled: boolean): Promise<number> {
  return postJson("/api/push/settings", { enabled });
}

export interface BrowserSubscription {
  endpoint: string;
  p256dh: string;
  auth: string;
}

function subscriptionKeys(subscription: PushSubscription): BrowserSubscription {
  const key = subscription.getKey("p256dh");
  const auth = subscription.getKey("auth");
  const b64 = (buffer: ArrayBuffer | null) =>
    buffer ? btoa(String.fromCharCode(...new Uint8Array(buffer))) : "";
  return {
    endpoint: subscription.endpoint,
    p256dh: b64(key).replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/, ""),
    auth: b64(auth).replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/, ""),
  };
}

export async function registerBrowserPush(vapidKey: string): Promise<BrowserSubscription | null> {
  if (!("serviceWorker" in navigator) || !("PushManager" in window)) return null;
  const registration = await navigator.serviceWorker.ready;
  const existing = await registration.pushManager.getSubscription();
  const subscription =
    existing ??
    (await registration.pushManager.subscribe({
      userVisibleOnly: true,
      applicationServerKey: b64ToBytes(vapidKey) as BufferSource,
    }));
  const keys = subscriptionKeys(subscription);
  const status = await postJson("/api/push/subscriptions", {
    endpoint: keys.endpoint,
    keys: { p256dh: keys.p256dh, auth: keys.auth },
  });
  return status === 200 || status === 201 ? keys : null;
}

export async function disableBrowserPush(): Promise<void> {
  const registration = await navigator.serviceWorker.ready;
  const subscription = await registration.pushManager.getSubscription();
  const endpoint = subscription?.endpoint ?? "";
  if (subscription) await subscription.unsubscribe();
  if (endpoint) await postJson("/api/push/subscriptions/unregister", { endpoint });
  await setPushEnabled(false);
}

export function pushSupported(): boolean {
  return (
    typeof window !== "undefined" &&
    "serviceWorker" in navigator &&
    "PushManager" in window &&
    window.isSecureContext
  );
}
