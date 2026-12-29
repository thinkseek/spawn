import {
  apiError,
  apiHeaders,
  live,
  reads,
  reportUnauthorizedStatus,
  subscribeAuthEpoch,
  subscribeAuthSync,
} from "./api.ts";
import { markFresh, markRevalidate } from "./validated.ts";
import { topicsOf, transportHealth, transportUp, type LiveSignal, type LiveTopic } from "./stream.ts";
import { ResourceStore } from "./framework/store.ts";
import { HOME_URL, peekHome } from "./homeApi.ts";
import { HomeSchemaError, normalizeHome, type Home } from "./homeModel.ts";
import { requestServiceWorkerUpdate } from "./buildHead.ts";
import { reloadForStaleChunk } from "./chunkReloadGuard.ts";

export const APP_STORE_MAX_ENTRIES = 64;
export const LIVE_MIN_GAP_MS = 750;

export const appStore = new ResourceStore<LiveSignal, LiveTopic>({
  reader: reads,
  markFresh,
  markRevalidate,
  resolveTopics: topicsOf,
  maxEntries: APP_STORE_MAX_ENTRIES,
  minInvalidationGapMs: LIVE_MIN_GAP_MS,
  headers: apiHeaders,
  fail: (status, detail) => {
    reportUnauthorizedStatus(status);
    return apiError(status, detail, "read");
  },
});

// A strict-schema failure means the shell is older than /api/home: ask for the new shell,
// then reload once for this build head (reloadForStaleChunk guards against a reload loop).
export function normalizeHomeForShell(raw: unknown): Home {
  try {
    return normalizeHome(raw);
  } catch (err) {
    if (err instanceof HomeSchemaError) {
      requestServiceWorkerUpdate();
      reloadForStaleChunk();
    }
    throw err;
  }
}

appStore.register<Home>({
  url: HOME_URL,
  normalize: normalizeHomeForShell,
  topics: ["fleet", "attention", "missions", "nodes", "approvals", "alerts"],
  pinned: true,
  initial: peekHome() ?? undefined,
  intervalMs: 5_000,
  liveIntervalMs: 20_000,
});

let bridgeInstalled = false;

export function ensureAppStoreBridge(): void {
  if (bridgeInstalled) return;
  bridgeInstalled = true;
  if (typeof document !== "undefined" && typeof document.visibilityState === "string") {
    appStore.setVisibility(document.visibilityState === "visible");
  }
  live.subscribe((signal) => {
    if (signal.kind === "status") {
      const stopLike =
        signal.status.state === "paused" ||
        signal.status.state === "unauthorized" ||
        signal.status.state === "idle";
      appStore.setSseConnected(transportUp(transportHealth(signal.status)), { kick: !stopLike });
    } else {
      appStore.invalidateSignal(signal);
    }
  });
  if (typeof document !== "undefined" && typeof document.addEventListener === "function") {
    document.addEventListener("visibilitychange", () => {
      appStore.setVisibility(document.visibilityState === "visible");
    });
  }
  subscribeAuthEpoch((_epoch, reason) => {
    appStore.resetData({ revalidate: reason !== "signed_out" });
  });
  subscribeAuthSync((event) => {
    if (event.kind === "unauthorized") {
      reads.clear();
      appStore.resetData({ revalidate: false });
    }
  });
}

ensureAppStoreBridge();
