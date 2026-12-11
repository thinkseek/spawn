import { ShieldAlert, WifiOff, X } from "lucide-react";
import { Suspense, useCallback, useEffect, useMemo, useRef, useState, useSyncExternalStore } from "react";

import {
  bindCurrentDeviceCookie,
  clearServeTokenForSignOut,
  fetchAttention,
  fetchAuthSession,
  fetchOverview,
  fetchSessionTail,
  getAuthCredentialSyncEpoch,
  getAuthEpoch,
  getAuthSyncEpoch,
  getInitialTokenProblem,
  getServeToken,
  live,
  logoutCurrentDevice,
  peekApi,
  peekAttention,
  peekOverview,
  probeAuth,
  reportUnauthorizedStatus,
  setServeToken,
  subscribeAuthEpoch,
  subscribeAuthSync,
  type AuthSessionInfo,
} from "./api";
import { PAGE_EVENTS } from "./sessionWindow";
import type { SessionTail } from "./api";
import { useStorePoll, type PollResult } from "./storePoll";
import { markNeedsHuman, needsHuman } from "./attention";
import { RouteErrorBoundary, retryableLazy } from "./components/RouteErrorBoundary";
import { MobileNav, LocaleSwitch, Sidebar, ThemeSwitch } from "./components/Sidebar";
import { TokenGate } from "./components/TokenGate";
import { CommandPalette } from "./components/CommandPalette";
import { useAttentionAlerts } from "./attentionAlerts";
import { actionDestination, subjectWords, type HomeActionItem } from "./homeModel";
import {
  createSignOutCoordinator,
  isDeviceTokenFormat,
  sessionRoleForVerifiedSession,
  shouldClearAfterLogout,
  shouldClearBearerAfterAutoBind,
  type SignOutResult,
} from "./deviceAuth";
import {
  FORBIDDEN_HOST_OR_ORIGIN_MESSAGE,
  authStateFromProbe,
  authStateOnUnauthorized,
  type AuthGateState,
  type AuthProbeResult,
  type SessionRole,
} from "./token";
import { FleetView } from "./components/fleet/FleetView";
import { DrawerFrame, PageFrame, tr, useLinkHealth, useLocale } from "./components/ui";
import { getLocale, navLabel } from "./i18n";
import type { Fleet } from "./fleet";
import { fetchFleet, peekFleet } from "./fleet";
import type { Missions } from "./missions";
import { fetchMissions, fetchMissionsSummary, normalizeMissions } from "./missions";
import { subscribeMasterContext, type MasterContext } from "./masterContext";
import { hashFor, missionTargetFromHash, routeFromHash, type MissionTarget, type NavView, type Route } from "./navigation";
import { fleetContext } from "./ordering";
import { agentNames } from "./home";
import { useHomePoll } from "./homeResource";
import { registerDataWarmers, registerRouteLoaders, scheduleIdlePrefetch, shouldSkipIdlePrefetch } from "./routePrefetch";
import { peekGlobalAgents, warmGlobalAgents } from "./agentRuntimeApi";
import { dismissServerStall, recordServerStall, serverStallNotice, updateSseLinkState } from "./linkHealth";
import { transportHealth, type LiveStatus } from "./stream";
import { Loading, Skeleton } from "./components/ui/skeleton";
import { useStableCallback } from "./hooks/useStableCallback";

// Only Overview (FleetView) stays in the main entry chunk; every secondary,
// diagnostic, trace, and chart view splits into its own on-demand chunk.
const loadAgentsConsoleView = () => import("./components/agents/AgentsConsoleView");
const loadCostView = () => import("./components/cost/CostView");
const loadFeatureMapView = () => import("./components/features/FeatureMapView");
const loadGradingView = () => import("./components/grading/GradingView");
const loadHardwareView = () => import("./components/hardware/HardwareView");
const loadMissionsView = () => import("./components/missions/MissionsView");
const loadScorecardView = () => import("./components/scorecard/ScorecardView");
const loadSessionsView = () => import("./components/SessionsView");
const loadShowView = () => import("./components/show/ShowView");
const loadStandaloneTerminalView = () => import("./components/agents/StandaloneTerminalView");
const loadDeviceAuthModal = () => import("./components/DeviceAuthModal");
const loadMasterDrawer = () => import("./components/MasterDrawer");

// Show is an unlisted wall-screen route: it loads when opened, never warmed.
registerRouteLoaders({
  agents: loadAgentsConsoleView,
  cost: loadCostView,
  devices: loadDeviceAuthModal,
  features: loadFeatureMapView,
  grading: loadGradingView,
  hardware: loadHardwareView,
  master: loadMasterDrawer,
  missions: loadMissionsView,
  scorecard: loadScorecardView,
  sessions: loadSessionsView,
});
// A pointer over a view's link also reads its first answer, so the view
// opens on it (the devices list is warmed per session, below).
registerDataWarmers({
  agents: warmGlobalAgents,
  cost: () => loadCostView().then((module) => module.warmCost()),
  features: () => loadFeatureMapView().then((module) => module.warmFeatureMap()),
  grading: () => loadGradingView().then((module) => module.warmGrading()),
  hardware: () => loadHardwareView().then((module) => module.warmHardware()),
});

const AgentsConsoleView = retryableLazy(() =>
  loadAgentsConsoleView().then((module) => ({ default: module.AgentsConsoleView })),
);
const CostView = retryableLazy(() =>
  loadCostView().then((module) => ({ default: module.CostView })),
);
const FeatureMapView = retryableLazy(() =>
  loadFeatureMapView().then((module) => ({ default: module.FeatureMapView })),
);
const GradingView = retryableLazy(() =>
  loadGradingView().then((module) => ({ default: module.GradingView })),
);
const HardwareView = retryableLazy(() =>
  loadHardwareView().then((module) => ({ default: module.HardwareView })),
);
const MissionsView = retryableLazy(() =>
  loadMissionsView().then((module) => ({ default: module.MissionsView })),
);
const ScorecardView = retryableLazy(() =>
  loadScorecardView().then((module) => ({ default: module.ScorecardView })),
);
const SessionsView = retryableLazy(() =>
  loadSessionsView().then((module) => ({ default: module.SessionsView })),
);
const ShowView = retryableLazy(() =>
  loadShowView().then((module) => ({ default: module.ShowView })),
);
const StandaloneTerminalView = retryableLazy(() =>
  loadStandaloneTerminalView().then((module) => ({ default: module.StandaloneTerminalView })),
);
const DeviceAuthModal = retryableLazy(() =>
  loadDeviceAuthModal().then((module) => ({
    default: module.DeviceAuthModal,
  })),
);
const MasterDrawer = retryableLazy(() =>
  loadMasterDrawer().then((module) => ({
    default: module.MasterDrawer,
  })),
);

const peekMissions = () => peekApi("/api/missions", normalizeMissions);
const peekMissionsSummary = () => peekApi("/api/missions?summary=1", normalizeMissions);

export type View = NavView;

const currentRoute = (): Route => routeFromHash(window.location.hash);

/** `?present`, in the query or the hash: the Show view alone, no chrome,
 * for a wall screen. */
function presenting(): boolean {
  const hashQuery = window.location.hash.split("?")[1] ?? "";
  return (
    new URLSearchParams(window.location.search).has("present") ||
    new URLSearchParams(hashQuery).has("present")
  );
}

export default function App() {
  const { locale } = useLocale();
  const [auth, setAuth] = useState<AuthGateState>({ kind: "checking" });
  const [probeSeq, setProbeSeq] = useState(0);
  const [signingOut, setSigningOut] = useState(false);
  const mounted = useRef(true);
  const probeGenRef = useRef(0);
  const activeProbeControllerRef = useRef<AbortController | null>(null);

  const invalidateAuthOps = useCallback(() => {
    probeGenRef.current += 1;
    activeProbeControllerRef.current?.abort();
    activeProbeControllerRef.current = null;
  }, []);

  const beginAuthOp = useCallback(() => {
    invalidateAuthOps();
    const controller = new AbortController();
    activeProbeControllerRef.current = controller;
    return { controller, gen: probeGenRef.current };
  }, [invalidateAuthOps]);

  useEffect(() => {
    mounted.current = true;
    return () => {
      mounted.current = false;
      invalidateAuthOps();
    };
  }, [invalidateAuthOps]);

  const dropToGate = useCallback(() => {
    invalidateAuthOps();
    const tokenBeforeStop = getServeToken();
    const epochBeforeStop = getAuthEpoch();
    const syncBeforeStop = getAuthSyncEpoch();
    live.stop();
    if (
      !mounted.current ||
      getServeToken() !== tokenBeforeStop ||
      getAuthEpoch() !== epochBeforeStop ||
      getAuthSyncEpoch() !== syncBeforeStop
    ) {
      return;
    }
    setAuth(authStateOnUnauthorized(getServeToken() !== null, getInitialTokenProblem()));
  }, [invalidateAuthOps]);

  const handleAuthenticated = useCallback(() => {
    invalidateAuthOps();
    setAuth({ kind: "authenticated", hasStoredToken: getServeToken() !== null });
  }, [invalidateAuthOps]);

  // The coordinator is built once; it calls through to the latest render's
  // invalidation without keeping the first render's scope alive.
  const invalidatePendingOps = useStableCallback(invalidateAuthOps);
  const signOutCoordinatorRef = useRef<ReturnType<typeof createSignOutCoordinator> | null>(null);
  if (signOutCoordinatorRef.current === null) {
    signOutCoordinatorRef.current = createSignOutCoordinator({
      isAppMounted: () => mounted.current,
      getToken: getServeToken,
      getEpoch: getAuthEpoch,
      getSync: getAuthCredentialSyncEpoch,
      getAuthSync: getAuthSyncEpoch,
      stopLive: () => live.stop(),
      invalidatePendingOps,
      logout: (body, signal) => logoutCurrentDevice(body, signal),
      clearTokenForSignOut: clearServeTokenForSignOut,
      onSignedOut: ({ problem }) =>
        setAuth({
          kind: "needs_token",
          reason: "missing_token",
          problem,
          hasStoredToken: false,
        }),
      onPendingChange: (pending) => {
        if (mounted.current) setSigningOut(pending);
      },
    });
  }

  const handleSignOut = useCallback(
    (options?: { revokeCurrent?: boolean }) =>
      signOutCoordinatorRef.current!.runSignOut(options),
    [],
  );

  const handleClearStoredAndRetry = useCallback(async (): Promise<boolean> => {
    const op = beginAuthOp();
    const tokenBeforeLogout = getServeToken();
    const epochBeforeLogout = getAuthEpoch();
    const credentialSyncBeforeLogout = getAuthCredentialSyncEpoch();
    const logoutRes = await logoutCurrentDevice(
      { revoke_current: false },
      op.controller.signal,
    ).catch(() => null);
    if (
      op.controller.signal.aborted ||
      !mounted.current ||
      probeGenRef.current !== op.gen ||
      !shouldClearAfterLogout(
        logoutRes,
        tokenBeforeLogout,
        getServeToken(),
        epochBeforeLogout,
        getAuthEpoch(),
        credentialSyncBeforeLogout,
        getAuthCredentialSyncEpoch(),
      )
    ) {
      return false;
    }
    if (
      !clearServeTokenForSignOut() ||
      op.controller.signal.aborted ||
      !mounted.current ||
      probeGenRef.current !== op.gen
    ) {
      return false;
    }
    const epochBeforeProbe = getAuthEpoch();
    const syncBeforeProbe = getAuthSyncEpoch();
    let result: AuthProbeResult;
    try {
      result = await probeAuth(op.controller.signal);
    } catch (cause) {
      if (activeProbeControllerRef.current === op.controller) {
        activeProbeControllerRef.current = null;
      }
      if (
        op.controller.signal.aborted ||
        !mounted.current ||
        probeGenRef.current !== op.gen ||
        getAuthEpoch() !== epochBeforeProbe ||
        getAuthSyncEpoch() !== syncBeforeProbe
      ) {
        return false;
      }
      setAuth({
        kind: "unreachable",
        message:
          cause instanceof Error
            ? cause.message
            : tr(getLocale(), "无法连接到服务端", "Cannot reach the server"),
        hasStoredToken: getServeToken() !== null,
      });
      return false;
    }
    if (activeProbeControllerRef.current === op.controller) {
      activeProbeControllerRef.current = null;
    }
    if (
      op.controller.signal.aborted ||
      !mounted.current ||
      probeGenRef.current !== op.gen ||
      getAuthEpoch() !== epochBeforeProbe ||
      getAuthSyncEpoch() !== syncBeforeProbe
    ) {
      return false;
    }
    setAuth(authStateFromProbe(result, getServeToken() !== null, getInitialTokenProblem()));
    return result.kind === "needs_token";
  }, [beginAuthOp]);

  const retryProbe = useCallback(() => {
    invalidateAuthOps();
    setAuth({ kind: "checking" });
    setProbeSeq((seq) => seq + 1);
  }, [invalidateAuthOps]);

  useEffect(() => {
    const op = beginAuthOp();
    const requestEpoch = getAuthEpoch();
    const requestSync = getAuthSyncEpoch();
    void probeAuth(op.controller.signal)
      .then((result) => {
        if (activeProbeControllerRef.current === op.controller) {
          activeProbeControllerRef.current = null;
        }
        if (
          op.controller.signal.aborted ||
          !mounted.current ||
          probeGenRef.current !== op.gen ||
          getAuthEpoch() !== requestEpoch ||
          getAuthSyncEpoch() !== requestSync
        ) {
          return;
        }
        setAuth(authStateFromProbe(result, getServeToken() !== null, getInitialTokenProblem()));
      })
      .catch((cause: unknown) => {
        if (activeProbeControllerRef.current === op.controller) {
          activeProbeControllerRef.current = null;
        }
        if (
          op.controller.signal.aborted ||
          !mounted.current ||
          probeGenRef.current !== op.gen ||
          getAuthEpoch() !== requestEpoch ||
          getAuthSyncEpoch() !== requestSync
        ) {
          return;
        }
        setAuth({
          kind: "unreachable",
          message: cause instanceof Error ? cause.message : tr(getLocale(), "无法连接到服务端", "Cannot reach the server"),
          hasStoredToken: getServeToken() !== null,
        });
      });
    return () => {
      op.controller.abort();
      if (activeProbeControllerRef.current === op.controller) {
        activeProbeControllerRef.current = null;
      }
    };
  }, [probeSeq, beginAuthOp]);

  useEffect(() => {
    const unsubscribe = subscribeAuthSync((event) => {
      if (event.kind === "unauthorized") {
        dropToGate();
        return;
      }
      if (event.kind === "signed_out") {
        invalidateAuthOps();
        const tokenBeforeStop = getServeToken();
        const epochBeforeStop = getAuthEpoch();
        const syncBeforeStop = getAuthSyncEpoch();
        live.stop();
        if (
          !mounted.current ||
          tokenBeforeStop !== null ||
          getServeToken() !== null ||
          getAuthEpoch() !== epochBeforeStop ||
          getAuthSyncEpoch() !== syncBeforeStop
        ) {
          return;
        }
        setAuth({
          kind: "needs_token",
          reason: "missing_token",
          problem: null,
          hasStoredToken: false,
        });
        return;
      }
      const op = beginAuthOp();
      const requestEpoch = getAuthEpoch();
      const requestSync = getAuthSyncEpoch();
      void probeAuth(op.controller.signal)
        .then((result) => {
          if (activeProbeControllerRef.current === op.controller) {
            activeProbeControllerRef.current = null;
          }
          if (
            op.controller.signal.aborted ||
            !mounted.current ||
            probeGenRef.current !== op.gen ||
            getAuthEpoch() !== requestEpoch ||
            getAuthSyncEpoch() !== requestSync
          ) {
            return;
          }
          const next = authStateFromProbe(result, getServeToken() !== null, getInitialTokenProblem());
          setAuth((current) =>
            current.kind === "authenticated" && next.kind === "authenticated" ? current : next,
          );
        })
        .catch((cause: unknown) => {
          if (activeProbeControllerRef.current === op.controller) {
            activeProbeControllerRef.current = null;
          }
          if (
            op.controller.signal.aborted ||
            !mounted.current ||
            probeGenRef.current !== op.gen ||
            getAuthEpoch() !== requestEpoch ||
            getAuthSyncEpoch() !== requestSync
          ) {
            return;
          }
          setAuth({
            kind: "unreachable",
            message: cause instanceof Error ? cause.message : tr(getLocale(), "无法连接到服务端", "Cannot reach the server"),
            hasStoredToken: getServeToken() !== null,
          });
        });
    });
    return () => {
      unsubscribe();
      invalidateAuthOps();
    };
  }, [dropToGate, beginAuthOp, invalidateAuthOps]);

  if (auth.kind === "checking") {
    return (
      // primitive-style-allow: this Loading is the unstyled status wrapper standing in for the whole app shell, so it wears the shell's own page colours
      <Loading
        label={tr(locale, "正在校验会话并连接控制面…", "Verifying session & connecting control plane…")}
        className="flex h-dvh w-full overflow-hidden bg-app-shell text-foreground"
      >
        <aside className="hidden w-52 shrink-0 border-r border-surface-border bg-surface p-3 md:flex md:flex-col md:gap-2.5">
          <div className="flex items-center gap-2 px-1 py-1.5">
            <Skeleton width={22} height={22} radius={6} />
            <Skeleton width={88} height={14} />
          </div>
          <div className="mt-2 space-y-2">
            {Array.from({ length: 6 }).map((_, idx) => (
              <Skeleton key={idx} width="100%" height={30} radius={8} />
            ))}
          </div>
        </aside>
        <div className="flex min-h-0 min-w-0 flex-1 flex-col bg-page-canvas">
          <div className="flex h-12 shrink-0 items-center justify-between border-b border-surface-border px-4 sm:px-5">
            <Skeleton width={120} height={16} />
            <div className="flex items-center gap-2 text-caption text-faint-foreground">
              <Skeleton width={76} height={24} radius={8} />
              <span>{tr(locale, "正在校验会话并连接控制面…", "Verifying session & connecting control plane…")}</span>
            </div>
          </div>
          <div className="mx-auto flex w-full max-w-[1280px] flex-1 flex-col gap-3 p-4 sm:p-5">
            <Skeleton width="100%" height={156} radius={12} />
            <div className="grid grid-cols-1 gap-3 lg:grid-cols-12">
              <div className="space-y-3 lg:col-span-7">
                <Skeleton width="100%" height={124} radius={12} />
                <Skeleton width="100%" height={196} radius={12} />
              </div>
              <div className="space-y-3 lg:col-span-5">
                <Skeleton width="100%" height={160} radius={12} />
                <Skeleton width="100%" height={160} radius={12} />
              </div>
            </div>
          </div>
        </div>
      </Loading>
    );
  }

  if (auth.kind === "needs_token") {
    return (
      <TokenGate
        reason={auth.reason}
        problem={auth.problem}
        hasStoredToken={auth.hasStoredToken}
        onAuthenticated={handleAuthenticated}
        onClearStoredAndRetry={handleClearStoredAndRetry}
      />
    );
  }

  if (auth.kind === "forbidden") {
    return (
      <div className="h-dvh w-full overflow-y-auto bg-page-canvas text-label text-foreground">
        <div className="flex min-h-full flex-col">
          <header className="flex shrink-0 items-center justify-end gap-2 px-4 pt-3 sm:px-6 sm:pt-4">
            <LocaleSwitch compact />
            <ThemeSwitch />
          </header>
          <main className="flex flex-1 items-center justify-center px-4 py-4 sm:px-6">
            <section className="w-full max-w-[400px] rounded-card bg-surface p-6 shadow-card sm:p-7">
              <div className="flex items-center gap-2.5 text-foreground">
                <ShieldAlert size={18} className="shrink-0 text-destructive" />
                <h1 className="text-title-sm font-semibold">
                  {tr(locale, "服务端拒绝访问", "Access denied")}
                </h1>
              </div>
              <p className="mt-2.5 rounded-control bg-fail-tint px-3 py-2 text-caption break-words text-destructive">
                {auth.message === FORBIDDEN_HOST_OR_ORIGIN_MESSAGE
                  ? tr(locale, "HTTP 403 · 当前访问地址未获允许", "HTTP 403 · This address is not allowed")
                  : auth.message}
              </p>
              <p className="mt-3 text-caption leading-relaxed text-faint-foreground">
                {tr(
                  locale,
                  "请确认访问地址正确；如经过反向代理，请检查其转发设置后重试。",
                  "Check the address you opened; behind a reverse proxy, check its forwarding settings, then retry.",
                )}
              </p>
              <div className="mt-4">
                <button
                  type="button"
                  onClick={retryProbe}
                  className="inline-flex h-11 w-full items-center justify-center rounded-control bg-inset px-4 text-caption font-medium text-muted-foreground shadow-hairline transition-colors hover:bg-surface-hover hover:text-foreground"
                >
                  {tr(locale, "重新检查", "Retry check")}
                </button>
              </div>
            </section>
          </main>
        </div>
      </div>
    );
  }

  if (auth.kind === "unreachable") {
    return (
      <div className="h-dvh w-full overflow-y-auto bg-page-canvas text-label text-foreground">
        <div className="flex min-h-full flex-col">
          <header className="flex shrink-0 items-center justify-end gap-2 px-4 pt-3 sm:px-6 sm:pt-4">
            <LocaleSwitch compact />
            <ThemeSwitch />
          </header>
          <main className="flex flex-1 items-center justify-center px-4 py-4 sm:px-6">
            <section className="w-full max-w-[400px] rounded-card bg-surface p-6 shadow-card sm:p-7">
              <div className="flex items-center gap-2.5 text-foreground">
                <WifiOff size={18} className="text-muted-foreground" />
                <h1 className="text-title-sm font-semibold">
                  {tr(locale, "无法连接 Spawn", "Cannot reach Spawn")}
                </h1>
              </div>
              <p className="mt-2.5 rounded-control bg-inset px-3 py-2 font-mono text-caption break-words text-muted-foreground">
                {auth.message}
              </p>
              <div className="mt-4 space-y-2.5">
                <button
                  type="button"
                  onClick={retryProbe}
                  className="inline-flex h-11 w-full items-center justify-center rounded-control bg-primary px-4 text-body font-semibold text-primary-foreground shadow-btn transition-opacity hover:opacity-90"
                >
                  {tr(locale, "重试连接", "Retry connection")}
                </button>
                {auth.hasStoredToken && (
                  <button
                    type="button"
                    onClick={() => void handleClearStoredAndRetry()}
                    className="inline-flex h-11 w-full items-center justify-center rounded-control bg-inset px-4 text-caption font-medium text-muted-foreground shadow-hairline hover:bg-surface-hover hover:text-foreground"
                  >
                    {tr(locale, "清除已保存的令牌并重试", "Clear saved token and retry")}
                  </button>
                )}
              </div>
            </section>
          </main>
        </div>
      </div>
    );
  }

  return (
    <DashboardShell
      hasStoredToken={auth.hasStoredToken}
      signingOut={signingOut}
      onSignOut={handleSignOut}
    />
  );
}

/** Re-render on each status of the page's live stream (stream.ts). */
function subscribeLiveStatus(onChange: () => void): () => void {
  const unsubscribe = live.subscribe((signal) => {
    if (signal.kind === "status") onChange();
  });
  return () => void unsubscribe();
}

const liveStatus = (): LiveStatus => live.status;

/** A stall the server reported on reconnect, once per incident (linkHealth.ts). */
function ServerStallBanner() {
  const { locale } = useLocale();
  const { serverStall } = useLinkHealth();
  if (!serverStall) return null;
  return (
    <div role="status" className="flex shrink-0 items-center gap-2 bg-wait-tint px-4 py-1.5 text-caption text-warning">
      <span className="min-w-0 flex-1 truncate">{serverStallNotice(serverStall, locale)}</span>
      <button
        type="button"
        onClick={dismissServerStall}
        aria-label={tr(locale, "关闭", "Dismiss")}
        className="grid size-6 shrink-0 place-items-center rounded-md hover:bg-surface-hover"
      >
        <X size={14} aria-hidden="true" />
      </button>
    </div>
  );
}

function DashboardShell({
  hasStoredToken,
  signingOut,
  onSignOut,
}: {
  hasStoredToken: boolean;
  signingOut: boolean;
  onSignOut: (options?: { revokeCurrent?: boolean }) => Promise<SignOutResult>;
}) {
  const { locale } = useLocale();
  // The live log (stream.ts, shared among tabs): every poll that names a
  // topic reads again when an event of it arrives, and polls slower while
  // the stream is live.
  useEffect(() => {
    live.start();
    const unsubscribe = live.subscribe((signal) => {
      if (signal.kind === "ready" && signal.recent_stall) recordServerStall(signal.recent_stall);
      if (signal.kind === "status") {
        const { state: sseState, error: sseError } = signal.status;
        if (sseState === "unauthorized") {
          const epochBeforeReport = getAuthEpoch();
          const syncBeforeReport = getAuthSyncEpoch();
          reportUnauthorizedStatus(401);
          if (
            getAuthEpoch() === epochBeforeReport &&
            getAuthSyncEpoch() === syncBeforeReport + 1
          ) {
            updateSseLinkState("offline", sseError ?? "HTTP 401");
          }
          return;
        }
        if (sseState === "live") {
          updateSseLinkState("connected", null);
        } else if (sseState === "probing") {
          updateSseLinkState("probing", null);
        } else if (sseState === "retrying") {
          updateSseLinkState("reconnecting", sseError);
        } else {
          updateSseLinkState("connecting", sseError);
        }
      }
    });
    return () => {
      unsubscribe();
      live.stop();
    };
  }, []);
  useEffect(() => {
    return scheduleIdlePrefetch(currentRoute().view);
  }, []);
  // Warm the agents and hardware once boot's own reads (Home, the session,
  // the live stream) have gone out, not beside them.
  useEffect(() => {
    if (shouldSkipIdlePrefetch()) return;
    const timer = window.setTimeout(() => {
      void warmGlobalAgents();
      void loadHardwareView()
        .then((module) => module.warmHardware())
        .catch(() => undefined);
    }, 1_500);
    return () => window.clearTimeout(timer);
  }, []);
  const [route, setRoute] = useState<Route>(currentRoute);
  // The Missions deep-link query (`?mission=` / `?task=`) is captured here at
  // App boot/hashchange: routeFromHash drops query params and the route-sync
  // effect canonicalizes the hash via replaceState before the lazy MissionsView
  // chunk finishes loading, so MissionsView must receive the target as a prop.
  const [missionTarget, setMissionTarget] = useState<MissionTarget>(() =>
    missionTargetFromHash(typeof window === "undefined" ? "" : window.location.hash),
  );
  const view = route.view;
  const overview = useStorePoll(
    "overview",
    fetchOverview,
    view === "sessions" ? 3_000 : 15_000,
    {
      live: ["overview"],
      initial: peekOverview,
      enabled: view === "sessions",
    },
  );
  // Home's one read model (`GET /api/home`): Home draws it, and the
  // sidebar's badge is its `act_count`, so the two never disagree. It is
  // adopted onto the shared ResourceStore singleton (#472): ETag/304 and
  // localStorage seed go through api.ts's `reads`, the six Home topics
  // wake it from the live stream, and the cadence switches fast (Overview)
  // vs slow (every other view). The returned PollResult shape is unchanged.
  const home = useHomePoll(view === "fleet" ? 5_000 : 15_000);
  // The board and the dispatcher's view (which agents are escalated) are
  // read only where they are shown: the Agents and Show views, and Home's
  // agent drawer (the Scorecard reads the board's health too). Elsewhere
  // the names and marks are the last ones read.
  const boardShown = view === "agents" || view === "show" || (view === "fleet" && route.detail !== null);
  const fleetPoll = useStorePoll("fleet", fetchFleet, boardShown ? 3_000 : 15_000, {
    live: ["fleet"],
    checked: true,
    initial: peekFleet,
    enabled: boardShown || view === "scorecard",
  });
  const attention = useStorePoll("attention", fetchAttention, 3_000, {
    live: ["attention"],
    initial: peekAttention,
    enabled: boardShown,
  });
  const needs = useMemo(
    () => (attention.data ? needsHuman(attention.data, fleetPoll.data?.agents ?? null) : null),
    [attention.data, fleetPoll.data],
  );
  const fleetData = useMemo<Fleet | null>(
    () =>
      fleetPoll.data && {
        ...fleetPoll.data,
        agents: markNeedsHuman(fleetPoll.data.agents, needs),
      },
    [fleetPoll.data, needs],
  );
  const fleet = useMemo<PollResult<Fleet>>(
    () => ({
      data: fleetData,
      error: fleetPoll.error,
      checkedAt: fleetPoll.checkedAt,
    }),
    [fleetData, fleetPoll.error, fleetPoll.checkedAt],
  );
  // The session last opened, kept while other views show; the route names
  // it while Sessions shows (`#/sessions/<id>`).
  const [pickedId, setPickedId] = useState<string | null>(null);
  const [railOpen, setRailOpen] = useState(false);
  const [authSessionState, setAuthSessionState] = useState<{
    epoch: number;
    info: AuthSessionInfo;
  } | null>(null);
  const [sessionRefreshSeq, setSessionRefreshSeq] = useState(0);
  const [masterOpen, setMasterOpen] = useState(false);
  const [masterContext, setMasterContext] = useState<MasterContext | undefined>(undefined);
  const [devicesOpen, setDevicesOpen] = useState(false);
  const openMaster = useCallback(() => {
    // The sidebar's plain "Master" opens without a page anchor; a view's
    // "Ask Master" trigger names its own.
    setMasterContext(undefined);
    setMasterOpen(true);
  }, []);
  // A view's "Ask Master" trigger: open the drawer on the anchor it names.
  useEffect(() => {
    return subscribeMasterContext((context) => {
      setMasterContext(context);
      setMasterOpen(true);
    });
  }, []);
  const openDevices = useCallback(() => setDevicesOpen(true), []);
  const handleSidebarSignOut = useCallback(() => {
    void onSignOut({ revokeCurrent: false });
  }, [onSignOut]);
  const autoBindAttemptedForTokenRef = useRef<string | null>(null);
  const authSyncGenRef = useRef(0);
  const shellMountedRef = useRef(true);
  useEffect(() => {
    shellMountedRef.current = true;
    return () => {
      shellMountedRef.current = false;
    };
  }, []);

  useEffect(() => {
    const bump = () => {
      setAuthSessionState(null);
      setSessionRefreshSeq((n) => n + 1);
    };
    const unsubEpoch = subscribeAuthEpoch(bump);
    const unsubSync = subscribeAuthSync(() => {
      authSyncGenRef.current += 1;
      bump();
    });
    return () => {
      unsubEpoch();
      unsubSync();
    };
  }, []);

  useEffect(() => {
    let cancelled = false;
    const controller = new AbortController();
    const requestEpoch = getAuthEpoch();
    const requestSyncGen = authSyncGenRef.current;
    const loadSession = async () => {
      const res = await fetchAuthSession(controller.signal).catch(() => null);
      if (
        cancelled ||
        controller.signal.aborted ||
        getAuthEpoch() !== requestEpoch ||
        authSyncGenRef.current !== requestSyncGen
      ) {
        return;
      }
      if (!res || !res.ok) {
        setAuthSessionState(null);
        return;
      }
      setAuthSessionState({ epoch: requestEpoch, info: res.data });

      const currentBearer = getServeToken();
      if (
        res.data.authenticated &&
        !res.data.cookie_bound &&
        currentBearer &&
        isDeviceTokenFormat(currentBearer) &&
        autoBindAttemptedForTokenRef.current !== currentBearer
      ) {
        autoBindAttemptedForTokenRef.current = currentBearer;
        const epochBeforeBind = getAuthEpoch();
        const syncGenBeforeBind = authSyncGenRef.current;
        const bind = await bindCurrentDeviceCookie({ mint_new: false }, controller.signal).catch(
          () => null,
        );
        // Only once the browser has sent the cookie back, and only if the
        // bound bearer is still active with no concurrent auth-epoch swap
        // (`bindCurrentDeviceCookie` advances the auth epoch by 1 on `bound`).
        if (
          shellMountedRef.current &&
          shouldClearBearerAfterAutoBind(
            bind,
            currentBearer,
            getServeToken(),
            epochBeforeBind,
            getAuthEpoch(),
            syncGenBeforeBind,
            authSyncGenRef.current,
          )
        ) {
          setServeToken(null, { keepLive: true });
        }
      }
    };

    void loadSession();
    return () => {
      cancelled = true;
      controller.abort();
    };
  }, [hasStoredToken, sessionRefreshSeq]);

  const currentAuthEpoch = getAuthEpoch();
  const authSession =
    authSessionState !== null && authSessionState.epoch === currentAuthEpoch
      ? authSessionState.info
      : null;
  const tokenRole = useMemo<SessionRole>(
    () => sessionRoleForVerifiedSession(authSession, getServeToken()),
    [authSession, hasStoredToken, sessionRefreshSeq, currentAuthEpoch],
  );
  const canSignOut = hasStoredToken || Boolean(authSession?.cookie_bound);
  // Only a session that may list devices reads the list ahead of a click.
  const canListDevices = Boolean(authSession?.can_mutate);
  useEffect(() => {
    registerDataWarmers({
      devices: canListDevices
        ? () => loadDeviceAuthModal().then((module) => module.warmDevices())
        : undefined,
    });
  }, [canListDevices]);
  const selectAgentAddress = useCallback(
    (agent: string | null) =>
      setRoute((curr) =>
        curr.view === "agents" ? { view: "agents", detail: agent } : curr,
      ),
    [],
  );
  // Read where missions are shown or counted: the whole board on Missions,
  // the summary on the Scorecard, Cost and the agent board's names.
  const missionsKey = view === "missions" ? "missions" : "missions:summary";
  const fetchMissionsForView = view === "missions" ? fetchMissions : fetchMissionsSummary;
  const missionsInitial = useCallback(
    () =>
      view === "missions"
        ? (peekMissions() ?? peekMissionsSummary())
        : (peekMissionsSummary() ?? peekMissions()),
    [view],
  );
  const missions = useStorePoll<Missions>(
    missionsKey,
    fetchMissionsForView,
    view === "missions" ? 5_000 : 15_000,
    {
      live: ["missions"],
      checked: true,
      initial: missionsInitial,
      enabled: view === "missions" || view === "scorecard" || view === "cost" || boardShown,
    },
  );
  const context = useMemo(() => fleetContext(missions.data), [missions.data]);
  // One name per agent (design §4.5), unique across the board.
  const pollNames = useMemo(() => agentNames(fleetPoll.data?.agents ?? [], context), [fleetPoll.data, context]);
  // The badge: what Home's queue asks the owner to act on, the server's count.
  // The sidebar's "server unreachable" is the live stream's alone (issue
  // #622): a board whose read fails says so where it is drawn.
  const streamStatus = useSyncExternalStore(subscribeLiveStatus, liveStatus, liveStatus);
  const transport = useMemo(() => transportHealth(streamStatus), [streamStatus]);
  const humanCount = useMemo(
    () => ({
      count: home.data?.action_required.act_count ?? 0,
      error: home.data ? null : home.error,
    }),
    [home.data, home.error],
  );
  // The tab title's `(N)` and the opt-in desktop alert, each opening its item.
  useAttentionAlerts(humanCount.count, home.data?.action_required.items ?? null, (item: HomeActionItem) => {
    const to = actionDestination(item);
    const href = to?.kind === "hash" ? to.href : hashFor({ view: "fleet", detail: to?.sessionId ?? null });
    return { title: subjectWords(item, locale, Date.now()).title, href };
  });
  const setView = useCallback((next: View) => setRoute({ view: next, detail: null }), []);
  const showAgents = useCallback(() => setView("agents"), [setView]);
  const showMissions = useCallback(() => setView("missions"), [setView]);
  const showHardware = useCallback(
    (node?: string | null) => setRoute({ view: "hardware", detail: node ?? null }),
    [],
  );
  const selectTerminalAddress = useCallback(
    (address: string | null) => setRoute({ view: "terminal", detail: address }),
    [],
  );
  const openAgentsConsole = useCallback(
    (address: string | null) => setRoute({ view: "agents", detail: address }),
    [],
  );
  const setCoverage = useCallback(
    (open: boolean) => setRoute({ view: "features", detail: open ? "coverage" : null }),
    [],
  );
  const selectFleetAgent = useCallback((agent: string | null) => setRoute({ view: "fleet", detail: agent }), []);

  useEffect(() => {
    const next = hashFor(route, window.location.hash);
    if (window.location.hash !== next) {
      window.history.replaceState(null, "", next);
    }
  }, [route]);

  useEffect(() => {
    const onHash = () => {
      setRoute(currentRoute());
      setMissionTarget(missionTargetFromHash(window.location.hash));
    };
    window.addEventListener("hashchange", onHash);
    return () => window.removeEventListener("hashchange", onHash);
  }, []);

  /** Open one session: the Sessions view with it selected, named in the hash. */
  const selectSession = useCallback((sessionId: string) => {
    setPickedId(sessionId);
    setRoute({ view: "sessions", detail: sessionId });
  }, []);
  const openTimeline = selectSession;

  // Which session shows: the one the hash names (a picker choice, a link
  // from Grading, a pasted URL), else the last one opened, else the newest.
  const routedId = route.view === "sessions" ? route.detail : null;
  useEffect(() => {
    if (routedId !== null) setPickedId(routedId);
  }, [routedId]);
  const selectedId = routedId ?? pickedId ?? overview.data?.sessions[0]?.session_id ?? null;

  // The session poll runs only in the Sessions view. R2 P1-1: the raw
  // selected id is namespaced with an explicit `session:` prefix (and the
  // hook layer adds `poll:`), so a deep link such as `/sessions/overview`
  // or `/sessions/%2Fapi%2Fhome` can never collide with the Overview
  // poll's raw `overview` key or the Home URL resource `/api/home`.
  const sessionKey = view === "sessions" ? (selectedId ? `session:${selectedId}` : "session:none") : "session:hidden";
  const session = useStorePoll<SessionTail | null>(sessionKey, (signal) =>
    view === "sessions" && selectedId
      ? fetchSessionTail(selectedId, PAGE_EVENTS, signal)
      : Promise.resolve(null),
  );

  // `session.data` lags one render behind a selection change; never show the
  // previous session under the new header.
  const detail = session.data?.session_id === selectedId ? session.data : null;
  const summary =
    overview.data?.sessions.find((entry) => entry.session_id === selectedId) ??
    null;
  const freshness = detail?.freshness ?? null;
  const error = overview.error ?? session.error;
  const agentId = detail?.agent_id || summary?.agent_id || null;
  const sessionId = detail?.session_id ?? selectedId;
  const sessionName = sessionId ? (pollNames.get(sessionId) ?? null) : null;
  const rsi = overview.data?.rsi ?? null;
  const observation = summary?.observation ?? null;

  if (view === "show" && presenting()) {
    return (
      <div className="flex h-dvh w-full overflow-hidden bg-page-canvas text-label text-foreground">
        <RouteErrorBoundary resetKey="show">
          <Suspense fallback={null}>
            <ShowView fleet={fleet} present />
          </Suspense>
        </RouteErrorBoundary>
      </div>
    );
  }

  if (view === "terminal") {
    return (
      <div className="flex h-dvh w-full overflow-hidden bg-page-canvas text-label text-foreground">
        <RouteErrorBoundary resetKey={`terminal:${sessionRefreshSeq}:${route.detail ?? ""}`}>
          <Suspense fallback={<PageFrame title={navLabel("terminal", locale)} />}>
            <StandaloneTerminalView
              key={sessionRefreshSeq}
              address={route.detail}
              role={tokenRole}
              onSelectAddress={selectTerminalAddress}
              onBackToConsole={openAgentsConsole}
            />
          </Suspense>
        </RouteErrorBoundary>
      </div>
    );
  }

  return (
    <div className="flex h-dvh w-full flex-col overflow-hidden bg-app-shell text-label text-foreground md:flex-row">
      <MobileNav
        view={view}
        transport={transport}
        attention={humanCount}
        onNavigate={setView}
        onOpenMaster={openMaster}
        onOpenDevices={openDevices}
        deviceLabel={authSession?.device?.label ?? null}
        onSignOut={canSignOut ? handleSidebarSignOut : undefined}
      />
      <Sidebar
        view={view}
        transport={transport}
        attention={humanCount}
        onNavigate={setView}
        onOpenMaster={openMaster}
        onOpenDevices={openDevices}
        deviceLabel={authSession?.device?.label ?? null}
        onSignOut={canSignOut ? handleSidebarSignOut : undefined}
      />
      <CommandPalette
        data={{
          agents: fleetPoll.data?.agents ?? [],
          names: pollNames,
          terminals: peekGlobalAgents,
          missions: missions.data?.missions ?? [],
          nodes: home.data?.cluster.nodes ?? [],
          onOpenMaster: openMaster,
          onOpenDevices: openDevices,
        }}
      />

      <div className="flex min-h-0 min-w-0 flex-1 flex-col">
      <ServerStallBanner />
      {view === "fleet" ? (
        <FleetView
          home={home}
          fleet={fleet}
          context={context}
          onShowMissions={showMissions}
          onShowAgents={showAgents}
          onOpenMaster={openMaster}
          onShowHardware={showHardware}
          selectedId={route.detail}
          onSelect={selectFleetAgent}
          onOpenTimeline={openTimeline}
        />
      ) : (
        <RouteErrorBoundary resetKey={view === "features" ? view : `${view}:${route.detail ?? ""}`}>
          <Suspense fallback={<PageFrame title={navLabel(view, locale)} />}>
          {view === "agents" ? (
            <AgentsConsoleView
              role={tokenRole}
              selectedAddress={route.detail}
              onSelectAddress={selectAgentAddress}
              fleet={{ agents: fleet.data?.agents ?? null, error: fleet.error, checkedAt: fleet.checkedAt ?? null }}
              onOpenAgent={selectFleetAgent}
              initialAgents={peekGlobalAgents()}
            />
          ) : view === "missions" ? (
            <MissionsView missions={missions} target={missionTarget} />
          ) : view === "grading" ? (
            <GradingView />
          ) : view === "features" ? (
            <FeatureMapView
              onOpenSession={openTimeline}
              coverage={route.detail === "coverage"}
              onCoverageChange={setCoverage}
            />
          ) : view === "scorecard" ? (
            <ScorecardView missions={missions.data} health={fleetPoll.data?.health ?? null} />
          ) : view === "cost" ? (
            <CostView />
          ) : view === "hardware" ? (
            <HardwareView initialNode={route.detail} onSelectNode={showHardware} />
          ) : view === "show" ? (
            <ShowView fleet={fleet} present={false} />
          ) : (
            <SessionsView
              sessions={overview.data?.sessions ?? []}
              detail={detail}
              sessionError={session.error}
              freshness={freshness}
              error={error}
              agentId={agentId}
              sessionId={sessionId}
              sessionName={sessionName}
              rsi={rsi}
              observation={observation}
              selectedId={selectedId}
              pollNames={pollNames}
              railOpen={railOpen}
              onSelectSession={selectSession}
              onSetRailOpen={setRailOpen}
            />
          )}
          </Suspense>
        </RouteErrorBoundary>
      )}
      </div>

      {masterOpen && (
        <RouteErrorBoundary resetKey="master-drawer">
          <Suspense
            fallback={
              <DrawerFrame
                width="max-w-xl"
                title={tr(locale, "向主控发消息", "Message Master")}
                onClose={() => setMasterOpen(false)}
              />
            }
          >
            <MasterDrawer
              onClose={() => setMasterOpen(false)}
              context={masterContext}
              onClearContext={() => setMasterContext(undefined)}
            />
          </Suspense>
        </RouteErrorBoundary>
      )}
      {devicesOpen && (
        <RouteErrorBoundary resetKey="device-auth-modal">
          <Suspense
            fallback={
              <DrawerFrame
                width="max-w-2xl"
                title={tr(locale, "设备与访问", "Devices & access")}
                onClose={() => setDevicesOpen(false)}
              />
            }
          >
            <DeviceAuthModal
              session={authSession}
              hasStoredToken={hasStoredToken}
              appSigningOut={signingOut}
              onClose={() => setDevicesOpen(false)}
              onSessionChanged={() => {
                setAuthSessionState(null);
                setSessionRefreshSeq((n) => n + 1);
              }}
              onSignOut={onSignOut}
            />
          </Suspense>
        </RouteErrorBoundary>
      )}
    </div>
  );
}

