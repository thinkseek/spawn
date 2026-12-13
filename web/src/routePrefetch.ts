import { runSpeculativePreload } from "./chunkReloadGuard.ts";
import type { NavView } from "./navigation.ts";

export type ModuleLoader = () => Promise<unknown>;
/** What can be warmed: a view's chunk, or one of the two overlays any view
 * opens (the devices drawer and the Master drawer). */
export type PrefetchTarget = NavView | "devices" | "master";

/** Every view and overlay warmed in idle time after the first paint, most
 * visited first; each is a small chunk. */
export const PRIMARY_PREFETCH_ORDER: ReadonlyArray<PrefetchTarget> = [
  "missions",
  "agents",
  "features",
  "automation",
  "settings",
  "hardware",
  "devices",
  "cost",
  "sessions",
  "grading",
  "scorecard",
  "master",
];

/** How long a data warm-up counts: a second hover within it reads nothing. */
export const DATA_WARM_MS = 15_000;

export interface NetworkConnectionHint {
  saveData?: boolean;
  effectiveType?: string;
}

/** Return the ordered list of route chunks to prefetch after initial paint. */
export function prefetchPlan(activeView: NavView): PrefetchTarget[] {
  return PRIMARY_PREFETCH_ORDER.filter((view) => view !== activeView);
}

/** Respect browser Save-Data mode and slow 2G connections when considering idle prefetch. */
export function shouldSkipIdlePrefetch(connection?: NetworkConnectionHint | null): boolean {
  if (!connection) return false;
  if (connection.saveData === true) return true;
  return connection.effectiveType === "slow-2g" || connection.effectiveType === "2g";
}

/** Registry interface created via dependency inversion so Sidebar/shell helpers
 * can trigger prefetch without downward imports to feature view modules. */
export interface RoutePrefetcher {
  register(loaders: Partial<Record<PrefetchTarget, ModuleLoader>>): void;
  prefetch(view: PrefetchTarget): Promise<void>;
}

/** Build a deduplicated route-module prefetcher that retries if a previous load failed. */
export function createPrefetcher(
  initialLoaders: Partial<Record<PrefetchTarget, ModuleLoader>> = {},
): RoutePrefetcher {
  const registry: Partial<Record<PrefetchTarget, ModuleLoader>> = { ...initialLoaders };
  const inflight = new Map<PrefetchTarget, Promise<unknown>>();

  return {
    register(loaders) {
      Object.assign(registry, loaders);
    },
    prefetch(view) {
      const loader = registry[view];
      if (!loader) return Promise.resolve();
      const existing = inflight.get(view);
      if (existing) {
        return existing.then(
          () => undefined,
          () => undefined,
        );
      }
      const task = loader().catch((err) => {
        if (inflight.get(view) === task) inflight.delete(view);
        throw err;
      });
      inflight.set(view, task);
      return task.then(
        () => undefined,
        () => undefined,
      );
    },
  };
}

/** Warms a target's first read on intent (a pointer over its link, focus):
 * at most once per [`DATA_WARM_MS`], failures ignored. The read lands in
 * the page's read cache, so the view paints with it when it opens. */
export interface DataWarmer {
  register(warmers: Partial<Record<PrefetchTarget, ModuleLoader>>): void;
  warm(target: PrefetchTarget): void;
}

export function createDataWarmer(now: () => number = Date.now): DataWarmer {
  const registry: Partial<Record<PrefetchTarget, ModuleLoader>> = {};
  const warmedAt = new Map<PrefetchTarget, number>();
  return {
    register(warmers) {
      Object.assign(registry, warmers);
    },
    warm(target) {
      const warmer = registry[target];
      if (!warmer) return;
      const last = warmedAt.get(target);
      const at = now();
      if (last !== undefined && at - last < DATA_WARM_MS) return;
      warmedAt.set(target, at);
      void warmer().catch(() => {
        // A failed warm-up is retried by the next intent.
        if (warmedAt.get(target) === at) warmedAt.delete(target);
      });
    },
  };
}

const sharedPrefetcher = createPrefetcher();
const sharedWarmer = createDataWarmer();

/** Register route chunk loaders from the composition root (`App.tsx`). */
export function registerRouteLoaders(loaders: Partial<Record<PrefetchTarget, ModuleLoader>>): void {
  sharedPrefetcher.register(loaders);
}

/** Register first-read warmers from the composition root (`App.tsx`). */
export function registerDataWarmers(warmers: Partial<Record<PrefetchTarget, ModuleLoader>>): void {
  sharedWarmer.register(warmers);
}

/** Preload a view's split chunk (also warms Service Worker `/assets/*` cache).
 * Speculative by definition: its failure never reloads the page. */
export function prefetchView(view: PrefetchTarget): Promise<void> {
  return runSpeculativePreload(() => sharedPrefetcher.prefetch(view));
}

/** The user is about to open `target` (pointer over its link, focus): load
 * its chunk and warm its first read, so the click paints at once. */
export function prefetchIntent(target: PrefetchTarget): void {
  void prefetchView(target);
  sharedWarmer.warm(target);
}

/** Stagger idle-time chunk downloads after initial mount without competing with API reads. */
export function scheduleIdlePrefetch(activeView: NavView): () => void {
  if (typeof window === "undefined") return () => undefined;
  const nav = navigator as Navigator & { connection?: NetworkConnectionHint };
  if (shouldSkipIdlePrefetch(nav.connection)) return () => undefined;

  const queue = prefetchPlan(activeView);
  if (queue.length === 0) return () => undefined;

  let cancelled = false;
  let idleHandle: number | null = null;
  let idleMode: "idle" | "timeout" | null = null;
  let stepTimer: number | null = null;
  let idx = 0;

  const win = window as Window & {
    requestIdleCallback?: (cb: () => void, opts?: { timeout: number }) => number;
    cancelIdleCallback?: (id: number) => void;
  };

  const step = () => {
    if (cancelled || idx >= queue.length) return;
    if (typeof document !== "undefined" && document.visibilityState === "hidden") {
      stepTimer = window.setTimeout(step, 1_000);
      return;
    }
    const target = queue[idx];
    idx += 1;
    void prefetchView(target);
    if (idx < queue.length) {
      stepTimer = window.setTimeout(step, 250);
    }
  };

  if (typeof win.requestIdleCallback === "function") {
    idleMode = "idle";
    idleHandle = win.requestIdleCallback(step, { timeout: 2_500 });
  } else {
    idleMode = "timeout";
    idleHandle = window.setTimeout(step, 1_500);
  }

  return () => {
    cancelled = true;
    if (idleHandle !== null) {
      if (idleMode === "idle" && typeof win.cancelIdleCallback === "function") {
        win.cancelIdleCallback(idleHandle);
      } else {
        window.clearTimeout(idleHandle);
      }
    }
    if (stepTimer !== null) {
      window.clearTimeout(stepTimer);
    }
  };
}
