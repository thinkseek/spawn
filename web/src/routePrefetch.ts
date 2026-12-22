import { runSpeculativePreload } from "./chunkReloadGuard.ts";
import type { NavView } from "./navigation.ts";

export type ModuleLoader = () => Promise<unknown>;
export type PrefetchTarget = NavView | "devices" | "master";

export const PRIMARY_PREFETCH_ORDER: ReadonlyArray<PrefetchTarget> = [
  "inbox",
  "graft",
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
export const DATA_WARM_MS = 15_000;

export interface NetworkConnectionHint {
  saveData?: boolean;
  effectiveType?: string;
}

export const prefetchPlan = (activeView: NavView): PrefetchTarget[] =>
  PRIMARY_PREFETCH_ORDER.filter((v) => v !== activeView);

export const shouldSkipIdlePrefetch = (connection?: NetworkConnectionHint | null): boolean =>
  Boolean(
    connection &&
      (connection.saveData === true ||
        connection.effectiveType === "slow-2g" ||
        connection.effectiveType === "2g"),
  );

export interface RoutePrefetcher {
  register(loaders: Partial<Record<PrefetchTarget, ModuleLoader>>): void;
  prefetch(view: PrefetchTarget): Promise<void>;
}

const settleVoid = (p: Promise<unknown>): Promise<void> =>
  p.then(
    () => undefined,
    () => undefined,
  );

export function createPrefetcher(
  initialLoaders: Partial<Record<PrefetchTarget, ModuleLoader>> = {},
): RoutePrefetcher {
  const registry: Partial<Record<PrefetchTarget, ModuleLoader>> = { ...initialLoaders };
  const inflight = new Map<PrefetchTarget, Promise<unknown>>();
  return {
    register: (loaders) => Object.assign(registry, loaders),
    prefetch(view) {
      const loader = registry[view];
      if (!loader) return Promise.resolve();
      const existing = inflight.get(view);
      if (existing) return settleVoid(existing);
      const task = loader().catch((err) => {
        if (inflight.get(view) === task) inflight.delete(view);
        throw err;
      });
      inflight.set(view, task);
      return settleVoid(task);
    },
  };
}

export interface DataWarmer {
  register(warmers: Partial<Record<PrefetchTarget, ModuleLoader>>): void;
  warm(target: PrefetchTarget): void;
}

export function createDataWarmer(now: () => number = Date.now): DataWarmer {
  const registry: Partial<Record<PrefetchTarget, ModuleLoader>> = {};
  const warmedAt = new Map<PrefetchTarget, number>();
  return {
    register: (warmers) => Object.assign(registry, warmers),
    warm(target) {
      const warmer = registry[target];
      if (!warmer) return;
      const last = warmedAt.get(target);
      const at = now();
      if (last !== undefined && at - last < DATA_WARM_MS) return;
      warmedAt.set(target, at);
      void warmer().catch(() => {
        if (warmedAt.get(target) === at) warmedAt.delete(target);
      });
    },
  };
}

const sharedPrefetcher = createPrefetcher();
const sharedWarmer = createDataWarmer();

export const registerRouteLoaders = (loaders: Partial<Record<PrefetchTarget, ModuleLoader>>) =>
  sharedPrefetcher.register(loaders);
export const registerDataWarmers = (warmers: Partial<Record<PrefetchTarget, ModuleLoader>>) =>
  sharedWarmer.register(warmers);
export const prefetchView = (view: PrefetchTarget): Promise<void> =>
  runSpeculativePreload(() => sharedPrefetcher.prefetch(view));
export const prefetchIntent = (target: PrefetchTarget): void => {
  void prefetchView(target);
  sharedWarmer.warm(target);
};

export function scheduleIdlePrefetch(activeView: NavView): () => void {
  if (typeof window === "undefined") return () => undefined;
  const nav = navigator as Navigator & { connection?: NetworkConnectionHint };
  const queue = shouldSkipIdlePrefetch(nav.connection) ? [] : prefetchPlan(activeView);
  if (queue.length === 0) return () => undefined;

  let cancelled = false;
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
    void prefetchView(queue[idx++]);
    if (idx < queue.length) stepTimer = window.setTimeout(step, 250);
  };

  const useIdle = typeof win.requestIdleCallback === "function";
  const idleHandle = useIdle
    ? win.requestIdleCallback!(step, { timeout: 2_500 })
    : window.setTimeout(step, 1_500);

  return () => {
    cancelled = true;
    if (useIdle && typeof win.cancelIdleCallback === "function") win.cancelIdleCallback(idleHandle);
    else window.clearTimeout(idleHandle);
    if (stepTimer !== null) window.clearTimeout(stepTimer);
  };
}
