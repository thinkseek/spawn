// Client-side transport telemetry for live SSE status, HTTP read RTT, and in-flight reads.
import { tr, type Locale } from "./i18n.ts";
import type { ServerStall } from "./stream.ts";

export type SseLinkState = "connected" | "probing" | "connecting" | "reconnecting" | "offline";
export type LinkTone = "live" | "slow" | "reconnecting" | "offline";

export const SLOW_RTT_MS = 1_500;
export const SLOW_ENTER_MS = 2_000;
export const SLOW_EXIT_MS = 1_200;
export const SEVERE_RTT_MS = 4_000;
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

const createInitialSnapshot = (browserOnline = initialBrowserOnline()): LinkHealthSnapshot => ({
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
});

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
  )
    return;
  browserEventsBound = true;
  window.addEventListener("online", () => setBrowserOnline(true));
  window.addEventListener("offline", () => setBrowserOnline(false));
}

function patch(change: Partial<LinkHealthSnapshot>): void {
  snapshot = { ...snapshot, ...change };
  for (const listener of listeners) listener();
}

export const sseUp = (state: SseLinkState): boolean =>
  state === "connected" || state === "probing";

export type PollFailure = "auth" | "read" | "disconnected";

export const pollFailure = (error: string, sseState: SseLinkState): PollFailure =>
  sanitizeLinkError(error) === "HTTP 401" ? "auth" : sseUp(sseState) ? "read" : "disconnected";

export function deriveLinkTone(snap: LinkHealthSnapshot): LinkTone {
  const up = sseUp(snap.sseState);
  if (!up && (!snap.browserOnline || snap.sseState === "offline" || snap.consecutiveFailures >= 3))
    return "offline";
  if (snap.sseState === "reconnecting" || snap.sseState === "connecting") return "reconnecting";
  if (
    snap.consecutiveFailures > 0 ||
    snap.slowLatched ||
    (snap.avgRttMs !== null && snap.avgRttMs >= SLOW_ENTER_MS) ||
    (snap.lastRttMs !== null && snap.lastRttMs >= SEVERE_RTT_MS)
  )
    return "slow";
  return "live";
}

export function linkStatusLabel(snap: LinkHealthSnapshot, locale: Locale): string {
  const tone = deriveLinkTone(snap);
  const rtt = snap.lastRttMs !== null ? `${Math.round(snap.lastRttMs)}ms` : null;
  if (tone === "offline")
    return snap.browserOnline
      ? tr(locale, "连接中断", "Disconnected")
      : tr(locale, "网络离线", "Network offline");
  if (tone === "reconnecting") {
    return snap.sseState === "connecting" && snap.lastSuccessAt === null && snap.lastFailureAt === null
      ? tr(locale, "连接中", "Connecting")
      : tr(locale, "重连中", "Reconnecting");
  }
  if (tone === "slow")
    return rtt ? tr(locale, `延迟较高 ${rtt}`, `Slow ${rtt}`) : tr(locale, "响应偏慢", "Slow response");
  return rtt ? tr(locale, `在线 ${rtt}`, `Live ${rtt}`) : tr(locale, "实时在线", "Live");
}

export const recordReadStart = (): void => patch({ inFlight: snapshot.inFlight + 1 });

export function recordReadCancel(): void {
  if (snapshot.inFlight > 0) patch({ inFlight: snapshot.inFlight - 1 });
}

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
  patch({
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

const ERROR_PATTERNS: ReadonlyArray<readonly [RegExp, string]> = [
  [/\b401\b|unauthoriz/i, "HTTP 401"],
  [/\b403\b|forbidden/i, "HTTP 403"],
  [/\b404\b|not found/i, "HTTP 404"],
  [/\b429\b|rate limit/i, "HTTP 429"],
  [/timeout|timed out|abort/i, "timeout"],
  [/failed to fetch|network|eof|connection|offline|socket/i, "network"],
];

export function sanitizeLinkError(raw: string | null | undefined): string | null {
  const trimmed = raw?.trim();
  if (!trimmed) return null;
  const httpMatch = /\bHTTP\s+(\d{3})\b/i.exec(trimmed);
  if (httpMatch) return `HTTP ${httpMatch[1]}`;
  for (const [re, label] of ERROR_PATTERNS.slice(0, 4)) if (re.test(trimmed)) return label;
  const five = /\b(5\d{2})\b/.exec(trimmed);
  if (five) return `HTTP ${five[1]}`;
  for (const [re, label] of ERROR_PATTERNS.slice(4)) if (re.test(trimmed)) return label;
  return "transport error";
}

export function recordReadFailure(error: string, now = Date.now()): void {
  patch({
    inFlight: Math.max(0, snapshot.inFlight - 1),
    lastFailureAt: now,
    lastError: sanitizeLinkError(error) ?? "request failed",
    consecutiveFailures: snapshot.consecutiveFailures + 1,
  });
}

const holdsDisconnectGrace = (
  shown: SseLinkState,
  next: SseLinkState,
  browserOnline: boolean,
): boolean => browserOnline && sseUp(shown) && (next === "reconnecting" || next === "connecting");

function commitSse(sseState: SseLinkState, sseError: string | null): void {
  if (snapshot.sseState !== sseState || snapshot.sseError !== sseError)
    patch({ sseState, sseError });
}

function releaseHeldSse(show: boolean): void {
  if (graceTimer !== null) clearTimeout(graceTimer);
  graceTimer = null;
  const held = heldSse;
  heldSse = null;
  if (show && held) commitSse(held.sseState, held.sseError);
}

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

export function recordServerStall(stall: ServerStall): void {
  if (stall.detected_at_ms === lastStallAt) return;
  lastStallAt = stall.detected_at_ms;
  patch({ serverStall: stall });
}

export function dismissServerStall(): void {
  if (snapshot.serverStall) patch({ serverStall: null });
}

export function serverStallNotice(stall: ServerStall, locale: Locale): string {
  const seconds = `${(stall.duration_ms / 1_000).toFixed(1)}s`;
  const { load_1m: load, cpu_count: cores } = stall;
  if (load === null || cores === null)
    return tr(locale, `服务端刚才卡顿 ${seconds}，现已恢复`, `Server stalled for ${seconds} — recovered`);
  const shown = Number(load.toFixed(1));
  return tr(
    locale,
    `服务端刚才卡顿 ${seconds}（负载 ${shown} / ${cores} 核），现已恢复`,
    `Server stalled for ${seconds} (load ${shown} / ${cores} cores) — recovered`,
  );
}

export function setBrowserOnline(online: boolean): void {
  if (snapshot.browserOnline === online) return;
  patch({ browserOnline: online });
  if (!online) releaseHeldSse(true);
}

export function getLinkHealth(): LinkHealthSnapshot {
  bindBrowserOnlineEvents();
  return snapshot;
}

export function subscribeLinkHealth(listener: () => void): () => void {
  bindBrowserOnlineEvents();
  listeners.add(listener);
  return () => listeners.delete(listener);
}

export function resetLinkHealthForTests(browserOnline = true): void {
  releaseHeldSse(false);
  lastStallAt = null;
  snapshot = createInitialSnapshot(browserOnline);
  for (const listener of listeners) listener();
}
