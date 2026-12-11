/** Client-side transport telemetry for live SSE status, HTTP read RTT, and
 * in-flight network requests.
 *
 * Pure module at import time (`node --test` safe): subscribes via
 * `useSyncExternalStore` in React components without requiring DOM APIs at
 * evaluation time.
 */

import { tr, type Locale } from "./i18n.ts";
import type { ServerStall } from "./stream.ts";

/** The live stream's state as the shell shows it; `probing` is connected,
 * and being checked before any reconnect (stream.ts, issue #622). */
export type SseLinkState = "connected" | "probing" | "connecting" | "reconnecting" | "offline";
export type LinkTone = "live" | "slow" | "reconnecting" | "offline";

/** HTTP read latency threshold (ms) counting toward slow-read telemetry. */
export const SLOW_RTT_MS = 1_500;
/** EWMA latency threshold (ms) above which the link enters slow state. */
export const SLOW_ENTER_MS = 2_000;
/** Hysteresis exit threshold (ms); both latest and EWMA RTT must fall below this to recover. */
export const SLOW_EXIT_MS = 1_200;
/** Single-read latency spike (ms) severe enough to mark the link slow immediately. */
export const SEVERE_RTT_MS = 4_000;
/** A drop of the live stream shorter than this (a `spawn serve` rolling
 * restart, a Wi-Fi blip) is not shown: the shell stays live through it. */
export const DISCONNECT_GRACE_MS = 3_000;

export interface LinkHealthSnapshot {
  readonly sseState: SseLinkState;
  readonly sseError: string | null;
  readonly inFlight: number;
  readonly lastRttMs: number | null;
  readonly avgRttMs: number | null;
  readonly lastSuccessAt: number | null;
  readonly lastFailureAt: number | null;
  readonly lastError: string | null;
  readonly consecutiveFailures: number;
  readonly slowReads: number;
  readonly consecutiveSlowReads: number;
  readonly slowLatched: boolean;
  readonly browserOnline: boolean;
  /** The server's latest stall not yet dismissed (stall.rs, `event: ready`). */
  readonly serverStall: ServerStall | null;
}

function initialBrowserOnline(): boolean {
  try {
    return typeof navigator !== "undefined" && typeof navigator.onLine === "boolean"
      ? navigator.onLine
      : true;
  } catch {
    return true;
  }
}

function createInitialSnapshot(browserOnline = initialBrowserOnline()): LinkHealthSnapshot {
  return {
    sseState: browserOnline ? "connecting" : "offline",
    sseError: null,
    inFlight: 0,
    lastRttMs: null,
    avgRttMs: null,
    lastSuccessAt: null,
    lastFailureAt: null,
    lastError: null,
    consecutiveFailures: 0,
    slowReads: 0,
    consecutiveSlowReads: 0,
    slowLatched: false,
    browserOnline,
    serverStall: null,
  };
}

let snapshot: LinkHealthSnapshot = createInitialSnapshot();
const listeners = new Set<() => void>();
let browserEventsBound = false;
let heldSse: { sseState: SseLinkState; sseError: string | null } | null = null;
let graceTimer: ReturnType<typeof setTimeout> | null = null;
let lastStallAt: number | null = null;

function bindBrowserOnlineEvents(): void {
  if (
    browserEventsBound ||
    typeof window === "undefined" ||
    typeof window.addEventListener !== "function"
  ) {
    return;
  }
  browserEventsBound = true;
  window.addEventListener("online", () => setBrowserOnline(true));
  window.addEventListener("offline", () => setBrowserOnline(false));
}

function commit(next: LinkHealthSnapshot): void {
  snapshot = next;
  for (const listener of listeners) {
    listener();
  }
}

/** Whether the live stream carries signals now (connected, or probed). */
export function sseUp(state: SseLinkState): boolean {
  return state === "connected" || state === "probing";
}

/** What one board's failed read says (issue #622): `auth` a token to give,
 * `read` that board's read alone failed while the live stream is up (the
 * server is reached), `disconnected` the stream is down too. */
export type PollFailure = "auth" | "read" | "disconnected";

/** A board's failed read (its `error`) by the live stream's state. */
export function pollFailure(error: string, sseState: SseLinkState): PollFailure {
  if (sanitizeLinkError(error) === "HTTP 401") return "auth";
  return sseUp(sseState) ? "read" : "disconnected";
}

/** Pure derivation of overall transport health tone from the current
 * snapshot. While the live stream is up the server is reached: neither the
 * browser's `offline` (often false on loopback and on waking) nor failed
 * board reads (one read's failure, issue #622) make the link offline; the
 * reads that fail only make it slow. */
export function deriveLinkTone(snap: LinkHealthSnapshot): LinkTone {
  const up = sseUp(snap.sseState);
  if (!up && (!snap.browserOnline || snap.sseState === "offline" || snap.consecutiveFailures >= 3)) {
    return "offline";
  }
  if (snap.sseState === "reconnecting" || snap.sseState === "connecting") {
    return "reconnecting";
  }
  if (
    snap.consecutiveFailures > 0 ||
    snap.slowLatched ||
    (snap.avgRttMs !== null && snap.avgRttMs >= SLOW_ENTER_MS) ||
    (snap.lastRttMs !== null && snap.lastRttMs >= SEVERE_RTT_MS)
  ) {
    return "slow";
  }
  return "live";
}

/** Human-readable concise label for the transport badge in the active locale. */
export function linkStatusLabel(snap: LinkHealthSnapshot, locale: Locale): string {
  const tone = deriveLinkTone(snap);
  const rtt = snap.lastRttMs !== null ? `${Math.round(snap.lastRttMs)}ms` : null;
  switch (tone) {
    case "offline":
      if (!snap.browserOnline) {
        return tr(locale, "网络离线", "Network offline");
      }
      return tr(locale, "连接中断", "Disconnected");
    case "reconnecting":
      if (snap.sseState === "connecting" && snap.lastSuccessAt === null && snap.lastFailureAt === null) {
        return tr(locale, "连接中", "Connecting");
      }
      return tr(locale, "重连中", "Reconnecting");
    case "slow":
      return rtt
        ? tr(locale, `延迟较高 ${rtt}`, `Slow ${rtt}`)
        : tr(locale, "响应偏慢", "Slow response");
    case "live":
      return rtt ? tr(locale, `在线 ${rtt}`, `Live ${rtt}`) : tr(locale, "实时在线", "Live");
  }
}

/** Record an outgoing API read so UI telemetry can show non-blocking sync state. */
export function recordReadStart(): void {
  commit({
    ...snapshot,
    inFlight: snapshot.inFlight + 1,
  });
}

/** Balance an outgoing API read that aborted before settling. */
export function recordReadCancel(): void {
  if (snapshot.inFlight === 0) return;
  commit({
    ...snapshot,
    inFlight: Math.max(0, snapshot.inFlight - 1),
  });
}

/** Record a successful non-aborted API read with its measured round-trip time. */
export function recordReadSuccess(rttMs: number, now = Date.now()): void {
  const clampedRtt = Number.isFinite(rttMs) ? Math.max(0, Math.round(rttMs)) : 0;
  const nextAvg =
    snapshot.avgRttMs === null
      ? clampedRtt
      : Math.round(snapshot.avgRttMs * 0.65 + clampedRtt * 0.35);
  const isSlowRead = clampedRtt >= SLOW_RTT_MS;
  const consecutiveSlowReads = isSlowRead ? snapshot.consecutiveSlowReads + 1 : 0;
  const slowLatched =
    (snapshot.slowLatched ||
      consecutiveSlowReads >= 2 ||
      nextAvg >= SLOW_ENTER_MS ||
      clampedRtt >= SEVERE_RTT_MS) &&
    !(clampedRtt < SLOW_EXIT_MS && nextAvg < SLOW_EXIT_MS);
  commit({
    ...snapshot,
    inFlight: Math.max(0, snapshot.inFlight - 1),
    lastRttMs: clampedRtt,
    avgRttMs: nextAvg,
    lastSuccessAt: now,
    lastError: null,
    consecutiveFailures: 0,
    slowReads: isSlowRead ? snapshot.slowReads + 1 : snapshot.slowReads,
    consecutiveSlowReads,
    slowLatched,
  });
}

/** Reduce raw network/HTTP/SSE error strings into closed, non-sensitive
 * telemetry labels so internal URLs, paths, or server bodies never surface. */
export function sanitizeLinkError(raw: string | null | undefined): string | null {
  if (!raw) return null;
  const trimmed = raw.trim();
  if (!trimmed) return null;
  const httpMatch = /\bHTTP\s+(\d{3})\b/i.exec(trimmed);
  if (httpMatch) return `HTTP ${httpMatch[1]}`;
  if (/\b401\b|unauthoriz/i.test(trimmed)) return "HTTP 401";
  if (/\b403\b|forbidden/i.test(trimmed)) return "HTTP 403";
  if (/\b404\b|not found/i.test(trimmed)) return "HTTP 404";
  if (/\b429\b|rate limit/i.test(trimmed)) return "HTTP 429";
  if (/\b(5\d{2})\b/.test(trimmed)) {
    const code = /\b(5\d{2})\b/.exec(trimmed)?.[1];
    return code ? `HTTP ${code}` : "HTTP 5xx";
  }
  if (/timeout|timed out|abort/i.test(trimmed)) return "timeout";
  if (/failed to fetch|network|eof|connection|offline|socket/i.test(trimmed)) return "network";
  return "transport error";
}

/** Record a failed non-aborted API read with closed error classification. */
export function recordReadFailure(error: string, now = Date.now()): void {
  const normalizedError = sanitizeLinkError(error) ?? "request failed";
  commit({
    ...snapshot,
    inFlight: Math.max(0, snapshot.inFlight - 1),
    lastFailureAt: now,
    lastError: normalizedError,
    consecutiveFailures: snapshot.consecutiveFailures + 1,
  });
}

/** Whether the stream going from `shown` to `next` is held for
 * [`DISCONNECT_GRACE_MS`]: a drop from up to a (re)connect while the browser
 * is online. Offline, or a stream that was not up, shows at once. */
function holdsDisconnectGrace(shown: SseLinkState, next: SseLinkState, browserOnline: boolean): boolean {
  return browserOnline && sseUp(shown) && (next === "reconnecting" || next === "connecting");
}

function commitSse(sseState: SseLinkState, sseError: string | null): void {
  if (snapshot.sseState === sseState && snapshot.sseError === sseError) return;
  commit({ ...snapshot, sseState, sseError });
}

/** End the grace: show the held drop, if any (the stream is still down). */
function releaseHeldSse(show: boolean): void {
  if (graceTimer !== null) clearTimeout(graceTimer);
  graceTimer = null;
  const held = heldSse;
  heldSse = null;
  if (show && held) commitSse(held.sseState, held.sseError);
}

/** Update the live SSE stream state reported by `LiveStream`; a short drop
 * is held back ([`holdsDisconnectGrace`]) and shown only if it lasts. */
export function updateSseLinkState(
  sseState: SseLinkState,
  sseError: string | null = null,
): void {
  const normalizedError = sanitizeLinkError(sseError);
  if (holdsDisconnectGrace(snapshot.sseState, sseState, snapshot.browserOnline)) {
    heldSse = { sseState, sseError: normalizedError };
    graceTimer ??= setTimeout(() => releaseHeldSse(true), DISCONNECT_GRACE_MS);
    return;
  }
  releaseHeldSse(false);
  commitSse(sseState, normalizedError);
}

/** Keep a stall the server reported on `event: ready`; every later `ready`
 * repeats it for minutes, so one incident (`detected_at_ms`) shows once. */
export function recordServerStall(stall: ServerStall): void {
  if (stall.detected_at_ms === lastStallAt) return;
  lastStallAt = stall.detected_at_ms;
  commit({ ...snapshot, serverStall: stall });
}

/** The operator closed the stall notice. */
export function dismissServerStall(): void {
  if (snapshot.serverStall) commit({ ...snapshot, serverStall: null });
}

/** The stall notice: "Server stalled for 4.2s (load 18 / 8 cores) — recovered". */
export function serverStallNotice(stall: ServerStall, locale: Locale): string {
  const seconds = `${(stall.duration_ms / 1_000).toFixed(1)}s`;
  const { load_1m: load, cpu_count: cores } = stall;
  if (load === null || cores === null) {
    return tr(locale, `服务端刚才卡顿 ${seconds}，现已恢复`, `Server stalled for ${seconds} — recovered`);
  }
  const shown = Number(load.toFixed(1));
  return tr(
    locale,
    `服务端刚才卡顿 ${seconds}（负载 ${shown} / ${cores} 核），现已恢复`,
    `Server stalled for ${seconds} (load ${shown} / ${cores} cores) — recovered`,
  );
}

/** Update browser online/offline state from navigator events. The live
 * stream's state is the stream's to say: an `offline` the stream's probe
 * disproves leaves it connected ([`deriveLinkTone`]). */
export function setBrowserOnline(online: boolean): void {
  if (snapshot.browserOnline === online) return;
  commit({
    ...snapshot,
    browserOnline: online,
  });
  // The browser says offline: a drop held in grace shows now.
  if (!online) releaseHeldSse(true);
}

/** Current transport snapshot for synchronous reads / `useSyncExternalStore`. */
export function getLinkHealth(): LinkHealthSnapshot {
  bindBrowserOnlineEvents();
  return snapshot;
}

/** Subscribe to transport telemetry changes. Returns an unsubscribe callback. */
export function subscribeLinkHealth(listener: () => void): () => void {
  bindBrowserOnlineEvents();
  listeners.add(listener);
  return () => {
    listeners.delete(listener);
  };
}

/** Reset internal state; test-only helper for deterministic assertions. */
export function resetLinkHealthForTests(browserOnline = true): void {
  releaseHeldSse(false);
  lastStallAt = null;
  snapshot = createInitialSnapshot(browserOnline);
  for (const listener of listeners) {
    listener();
  }
}
