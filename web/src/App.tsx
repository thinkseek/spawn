import { MessageSquarePlus, ShieldAlert, WifiOff } from "lucide-react";
import {
  Suspense,
  useCallback,
  useEffect,
  useMemo,
  useRef,
  useState,
  useSyncExternalStore,
  type ComponentType,
  type ReactNode,
} from "react";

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
  readApi,
  reads,
  reportUnauthorizedStatus,
  setServeToken,
  subscribeAuthEpoch,
  subscribeAuthSync,
  type AuthSessionInfo,
  type SessionTail,
} from "./api";
import { PAGE_EVENTS } from "./sessionWindow";
import { useStorePoll, type PollResult } from "./storePoll";
import { markNeedsHuman, needsHuman } from "./attention";
import { RouteErrorBoundary, retryableLazy } from "./components/RouteErrorBoundary";
import { MobileNav, Sidebar } from "./components/Sidebar";
import { AuthGateShell } from "./components/AuthGateShell";
import { isPaletteShortcut } from "./commandPalette";
import { useAttentionAlerts } from "./attentionAlerts";
import { actionDestination, isOpsReason, normalizeHome, subjectWords, type HomeActionItem } from "./homeModel";
import { HOME_URL } from "./homeApi";
import { appStore } from "./appStore";
import {
  AUTH_SESSION_SLOW_RETRY_MS, AUTH_SESSION_TIMEOUT_MS, authSessionRetryDelayMs, createSignOutCoordinator,
  isDeviceTokenFormat, isTransientAuthSessionError, sessionRoleForVerifiedSession,
  shouldClearAfterLogout, shouldClearBearerAfterAutoBind, type SignOutResult,
} from "./deviceAuth";
import {
  FORBIDDEN_HOST_OR_ORIGIN_MESSAGE,
  authStateFromProbe,
  authStateOnUnauthorized,
  resolveSessionRole,
  type AuthGateState,
  type AuthProbeResult,
  type SessionRole,
} from "./token";
import {
  BTN_PRIMARY,
  BTN_SUBTLE,
  CloseBtn,
  DrawerFrame,
  FOCUS_RING,
  LinkHealthBadge,
  PageFrame,
  cx,
  tr,
  useLinkHealth,
  useLocale,
} from "./components/ui";
import { getLocale, navLabel } from "./i18n";
import { fetchFleet, peekFleet, type Fleet } from "./fleet";
import { fetchMissions, fetchMissionsSummary, normalizeMissions, type Missions } from "./missions";
import { subscribeMasterContext, type MasterContext } from "./masterContext";
import {
  hashFor,
  primaryEntryOf,
  routeContextFromHash,
  routeFromHash,
  withRouteContext,
  type NavView,
  type Route,
  type RouteContext,
} from "./navigation";
import { ProjectContextBar, WorkspaceSubnav } from "./components/WorkspaceChrome";
import { fleetContext, projectsNewRequestMissionId } from "./ordering";
import { agentNames } from "./home";
import { useHomePoll } from "./homeResource";
import { runSpeculativePreload } from "./chunkReloadGuard";
import {
  prefetchView,
  registerDataWarmers,
  registerRouteLoaders,
  scheduleIdlePrefetch,
  shouldSkipIdlePrefetch,
} from "./routePrefetch";
import { peekGlobalAgents, warmGlobalAgents } from "./globalAgents";
import { dismissServerStall, recordServerStall, serverStallNotice, updateSseLinkState } from "./linkHealth";
import { transportHealth, type LiveStatus } from "./stream";
import { Loading, Skeleton } from "./components/ui/skeleton";
import { useLatestRef, useMountedRef } from "./hooks/useCommon";
import { useStableCallback } from "./hooks/useStableCallback";
import { useGlobalTheme } from "./theme";

// Every view code-splits on demand; the initial route preloads its chunk during auth.
const lazyOf = <M, C extends ComponentType<any>>(load: () => Promise<M>, pick: (m: M) => C) =>
  retryableLazy(() => load().then((m) => ({ default: pick(m) }))) as C;

const loadNewChat = () => import("./components/NewChatDialog");
const NewChatDialog = lazyOf(loadNewChat, (m) => m.NewChatDialog);
const CommandPalette = lazyOf(() => import("./components/CommandPalette"), (m) => m.CommandPalette);
const TokenGate = lazyOf(() => import("./components/TokenGate"), (m) => m.TokenGate);

const LOADERS = {
  fleet: () => import("./components/fleet/FleetView"),
  agents: () => import("./components/agents/AgentsConsoleView"),
  automation: () => import("./components/automation/AutomationView"),
  cost: () => import("./components/cost/CostView"),
  devices: () => import("./components/DeviceAuthModal"),
  features: () => import("./components/features/FeatureMapView"),
  graft: () => import("./components/graft/GraftMonitorView"),
  grading: () => import("./components/grading/GradingView"),
  hardware: () => import("./components/hardware/HardwareView"),
  inbox: () => import("./components/inbox/InboxView"),
  master: () => import("./components/MasterDrawer"),
  missions: () => import("./components/missions/MissionsView"),
  scorecard: () => import("./components/scorecard/ScorecardView"),
  sessions: () => import("./components/SessionsView"),
  settings: () => import("./components/subscriptions/SubscriptionsView"),
  show: () => import("./components/show/ShowView"),
  terminal: () => import("./components/agents/StandaloneTerminalView"),
};
const loadSettingsPolicies = () => import("./components/settings/SettingsView");
const loadPushCard = () => import("./components/PushCardView");

const DOMAIN_WARMERS = {
  agents: warmGlobalAgents,
  automation: () => LOADERS.automation().then((m) => m.warmAutomations()),
  cost: () => LOADERS.cost().then((m) => m.warmCost()),
  features: () => LOADERS.features().then((m) => m.warmFeatureMap()),
  graft: () => LOADERS.graft().then((m) => m.warmGraftMonitor()),
  grading: () => LOADERS.grading().then((m) => m.warmGrading()),
  hardware: () => LOADERS.hardware().then((m) => m.warmHardware()),
  settings: () => LOADERS.settings().then((m) => m.warmSubscriptions()),
};
type DomainWarmer = keyof typeof DOMAIN_WARMERS;
const DOMAIN_FRESH_URL: Partial<Record<DomainWarmer, string>> = {
  features: "/api/features",
  graft: "/api/graft/monitor?window=24h",
  hardware: "/api/hardware?window=24h",
};
function warmDomain(view: DomainWarmer, signal?: AbortSignal): Promise<void> {
  return DOMAIN_WARMERS[view]().then(() => {
    const url = DOMAIN_FRESH_URL[view];
    if (url && signal && !signal.aborted) reads.markFreshFor(url, BOOT_WARM_FRESH_MS);
  });
}

registerRouteLoaders(LOADERS);
registerDataWarmers({
  agents: () => warmDomain("agents"),
  automation: () => warmDomain("automation"),
  cost: () => warmDomain("cost"),
  features: () => warmDomain("features"),
  graft: () => warmDomain("graft"),
  grading: () => warmDomain("grading"),
  hardware: () => warmDomain("hardware"),
  settings: () => warmDomain("settings"),
});

const FleetView = lazyOf(LOADERS.fleet, (m) => m.FleetView);
const AgentsConsoleView = lazyOf(LOADERS.agents, (m) => m.AgentsConsoleView);
const AutomationView = lazyOf(LOADERS.automation, (m) => m.AutomationView);
const CostView = lazyOf(LOADERS.cost, (m) => m.CostView);
const DeviceAuthModal = lazyOf(LOADERS.devices, (m) => m.DeviceAuthModal);
const FeatureMapView = lazyOf(LOADERS.features, (m) => m.FeatureMapView);
const GraftMonitorView = lazyOf(LOADERS.graft, (m) => m.GraftMonitorView);
const GradingView = lazyOf(LOADERS.grading, (m) => m.GradingView);
const HardwareView = lazyOf(LOADERS.hardware, (m) => m.HardwareView);
const InboxView = lazyOf(LOADERS.inbox, (m) => m.InboxView);
const MasterDrawer = lazyOf(LOADERS.master, (m) => m.MasterDrawer);
const MissionsView = lazyOf(LOADERS.missions, (m) => m.MissionsView);
const ScorecardView = lazyOf(LOADERS.scorecard, (m) => m.ScorecardView);
const SessionsView = lazyOf(LOADERS.sessions, (m) => m.SessionsView);
const SettingsView = lazyOf(loadSettingsPolicies, (m) => m.SettingsView);
const PushCardView = lazyOf(loadPushCard, (m) => m.PushCardView);
const SubscriptionsView = lazyOf(LOADERS.settings, (m) => m.SubscriptionsView);
const ShowView = lazyOf(LOADERS.show, (m) => m.ShowView);
const StandaloneTerminalView = lazyOf(LOADERS.terminal, (m) => m.StandaloneTerminalView);

const BOOT_WARM_FRESH_MS = 1_500;
const hasLikelyAuthenticatedSession = (): boolean =>
  getServeToken() !== null || reads.size > 0 || peekGlobalAgents() !== null;

function preloadRouteChunk(route: Route): void {
  if (route.view === "terminal" || (route.view === "agents" && route.detail !== null)) {
    void prefetchView("terminal");
    return;
  }
  if (route.view === "settings" && route.detail === "policies") {
    void runSpeculativePreload(loadSettingsPolicies);
    return;
  }
  void prefetchView(route.view);
}

function warmBootRead<T>(url: string, load: (signal: AbortSignal) => Promise<T>, signal: AbortSignal): void {
  void load(signal)
    .then(() => {
      if (!signal.aborted) reads.markFreshFor(url, BOOT_WARM_FRESH_MS);
    })
    .catch(() => undefined);
}

function warmInitialRouteData(route: Route, signal: AbortSignal): void {
  if (!hasLikelyAuthenticatedSession()) return;
  switch (route.view) {
    case "agents":
      void warmGlobalAgents();
      if (route.detail === null) {
        warmBootRead("/api/fleet", fetchFleet, signal);
        warmBootRead("/api/attention", fetchAttention, signal);
      }
      return;
    case "terminal":
      void warmGlobalAgents();
      return;
    case "fleet":
      void warmGlobalAgents();
      if (route.detail !== null) {
        warmBootRead("/api/fleet", fetchFleet, signal);
        warmBootRead("/api/attention", fetchAttention, signal);
      }
      return;
    case "inbox":
      warmBootRead(HOME_URL, (s) => readApi(HOME_URL, s, normalizeHome), signal);
      warmBootRead("/api/fleet", fetchFleet, signal);
      warmBootRead("/api/attention", fetchAttention, signal);
      warmBootRead("/api/missions", fetchMissions, signal);
      return;
    case "features":
    case "hardware":
      void warmDomain(route.view, signal).catch(() => undefined);
      return;
    case "missions":
      warmBootRead("/api/missions", fetchMissions, signal);
      return;
    case "automation":
      warmBootRead("/api/missions", fetchMissions, signal);
      void warmDomain("automation").catch(() => undefined);
      return;
    case "cost":
    case "grading":
      void warmDomain(route.view).catch(() => undefined);
      return;
    case "settings":
      if (route.detail !== "policies") void warmDomain("settings").catch(() => undefined);
      return;
    case "show":
      warmBootRead("/api/fleet", fetchFleet, signal);
      warmBootRead("/api/attention", fetchAttention, signal);
      return;
    case "scorecard":
    case "sessions":
      return;
  }
}

const peekMissions = () => peekApi("/api/missions", normalizeMissions);
const peekMissionsSummary = () => peekApi("/api/missions?summary=1", normalizeMissions);

export type View = NavView;

const currentRoute = (): Route => routeFromHash(window.location.hash);
const presenting = (): boolean =>
  new URLSearchParams(window.location.search).has("present") ||
  new URLSearchParams(window.location.hash.split("?")[1] ?? "").has("present");

const FULL_SUBTLE_BTN = cx(BTN_SUBTLE, "h-11 w-full justify-center bg-inset px-4");

function AuthStatusCard(p: { icon: ReactNode; title: string; children: ReactNode }) {
  return (
    <AuthGateShell maxWidth="max-w-[400px]">
      <div className="flex items-center gap-2.5 text-foreground">
        {p.icon}
        <h1 className="text-title-sm font-semibold">{p.title}</h1>
      </div>
      {p.children}
    </AuthGateShell>
  );
}

function LazyDrawer(p: {
  resetKey: string;
  width: string;
  title: string;
  onClose: () => void;
  children: ReactNode;
}) {
  return (
    <RouteErrorBoundary resetKey={p.resetKey}>
      <Suspense fallback={<DrawerFrame width={p.width} title={p.title} onClose={p.onClose} />}>
        {p.children}
      </Suspense>
    </RouteErrorBoundary>
  );
}

export default function App() {
  useGlobalTheme();
  const { t } = useLocale();
  const [auth, setAuth] = useState<AuthGateState>({ kind: "checking" });
  const [probeSeq, setProbeSeq] = useState(0);
  const [signingOut, setSigningOut] = useState(false);
  const mounted = useMountedRef();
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

  const runProbeWithOp = useCallback(
    async (op: { controller: AbortController; gen: number }, keepAuthWhenSame = false): Promise<AuthProbeResult | null> => {
      const requestEpoch = getAuthEpoch();
      const requestSync = getAuthSyncEpoch();
      const isStale = () =>
        op.controller.signal.aborted ||
        !mounted.current ||
        probeGenRef.current !== op.gen ||
        getAuthEpoch() !== requestEpoch ||
        getAuthSyncEpoch() !== requestSync;
      try {
        const result = await probeAuth(op.controller.signal);
        if (activeProbeControllerRef.current === op.controller) activeProbeControllerRef.current = null;
        if (isStale()) return null;
        const next = authStateFromProbe(result, getServeToken() !== null, getInitialTokenProblem());
        setAuth((cur) => (keepAuthWhenSame && cur.kind === "authenticated" && next.kind === "authenticated" ? cur : next));
        return result;
      } catch (cause) {
        if (activeProbeControllerRef.current === op.controller) activeProbeControllerRef.current = null;
        if (isStale()) return null;
        setAuth({
          kind: "unreachable",
          message: cause instanceof Error ? cause.message : tr(getLocale(), "无法连接到服务端", "Cannot reach the server"),
          hasStoredToken: getServeToken() !== null,
        });
        return null;
      }
    },
    [mounted],
  );

  useEffect(() => () => invalidateAuthOps(), [invalidateAuthOps]);

  const stopLiveIfCurrent = useCallback(
    (requireNullToken = false): boolean => {
      invalidateAuthOps();
      const tokenBefore = getServeToken();
      const epochBefore = getAuthEpoch();
      const syncBefore = getAuthSyncEpoch();
      live.stop();
      if (!mounted.current || getAuthEpoch() !== epochBefore || getAuthSyncEpoch() !== syncBefore) {
        return false;
      }
      return requireNullToken ? tokenBefore === null && getServeToken() === null : getServeToken() === tokenBefore;
    },
    [invalidateAuthOps, mounted],
  );

  const dropToGate = useCallback(() => {
    if (!stopLiveIfCurrent()) return;
    setAuth(authStateOnUnauthorized(getServeToken() !== null, getInitialTokenProblem()));
  }, [stopLiveIfCurrent]);

  const handleAuthenticated = useCallback(() => {
    invalidateAuthOps();
    setAuth({ kind: "authenticated", hasStoredToken: getServeToken() !== null });
  }, [invalidateAuthOps]);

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
        setAuth({ kind: "needs_token", reason: "missing_token", problem, hasStoredToken: false }),
      onPendingChange: (pending) => {
        if (mounted.current) setSigningOut(pending);
      },
    });
  }

  const handleSignOut = useCallback(
    (options?: { revokeCurrent?: boolean }) => signOutCoordinatorRef.current!.runSignOut(options),
    [],
  );

  const handleClearStoredAndRetry = useCallback(async (): Promise<boolean> => {
    const op = beginAuthOp();
    const tokenBefore = getServeToken();
    const epochBefore = getAuthEpoch();
    const credSyncBefore = getAuthCredentialSyncEpoch();
    const logoutRes = await logoutCurrentDevice({ revoke_current: false }, op.controller.signal).catch(() => null);
    if (
      op.controller.signal.aborted ||
      !mounted.current ||
      probeGenRef.current !== op.gen ||
      !shouldClearAfterLogout(
        logoutRes,
        tokenBefore,
        getServeToken(),
        epochBefore,
        getAuthEpoch(),
        credSyncBefore,
        getAuthCredentialSyncEpoch(),
      )
    ) {
      return false;
    }
    if (!clearServeTokenForSignOut() || op.controller.signal.aborted || !mounted.current || probeGenRef.current !== op.gen) {
      return false;
    }
    return (await runProbeWithOp(op))?.kind === "needs_token";
  }, [beginAuthOp, mounted, runProbeWithOp]);

  const retryProbe = useCallback(() => {
    invalidateAuthOps();
    setAuth({ kind: "checking" });
    setProbeSeq((s) => s + 1);
  }, [invalidateAuthOps]);

  useEffect(() => {
    const op = beginAuthOp();
    const warmController = new AbortController();
    const initialRoute = currentRoute();
    // Kick off lazy view chunk + likely-authenticated data warming in parallel with probeAuth().
    preloadRouteChunk(initialRoute);
    warmInitialRouteData(initialRoute, warmController.signal);
    // Warm Home's primary read through appStore in parallel with probeAuth so retain() joins
    // the in-flight read instead of serializing a second /api/home round trip after auth.
    const releaseHomeWarm = initialRoute.view === "fleet" ? appStore.retain(HOME_URL) : null;
    void runProbeWithOp(op).then((result) => {
      if (result !== null && result.kind !== "authenticated") warmController.abort();
      if (result === null || result.kind !== "authenticated") releaseHomeWarm?.();
    });
    return () => {
      releaseHomeWarm?.();
      warmController.abort();
      op.controller.abort();
      if (activeProbeControllerRef.current === op.controller) activeProbeControllerRef.current = null;
    };
  }, [probeSeq, beginAuthOp, runProbeWithOp]);

  useEffect(() => {
    const unsubscribe = subscribeAuthSync((event) => {
      if (event.kind === "unauthorized") return dropToGate();
      if (event.kind === "signed_out") {
        if (stopLiveIfCurrent(true)) {
          setAuth({ kind: "needs_token", reason: "missing_token", problem: null, hasStoredToken: false });
        }
        return;
      }
      void runProbeWithOp(beginAuthOp(), true);
    });
    return () => {
      unsubscribe();
      invalidateAuthOps();
    };
  }, [dropToGate, stopLiveIfCurrent, beginAuthOp, invalidateAuthOps, runProbeWithOp]);

  if (auth.kind === "checking") {
    const checkingLabel = t("正在校验会话并连接控制面…", "Verifying session & connecting control plane…");
    return (
      // primitive-style-allow: this Loading is the unstyled status wrapper standing in for the whole app shell, so it wears the shell's own page colours
      <Loading label={checkingLabel} className="flex h-dvh w-full overflow-hidden bg-app-shell text-foreground">
        <aside className="hidden w-52 shrink-0 border-r border-surface-border bg-surface p-3 md:flex md:flex-col md:gap-2.5">
          <div className="flex items-center gap-2 px-1 py-1.5">
            <Skeleton width={22} height={22} radius={6} />
            <Skeleton width={88} height={14} />
          </div>
          <div className="mt-2 space-y-2">
            {Array.from({ length: 6 }, (_, idx) => (
              <Skeleton key={idx} width="100%" height={30} radius={8} />
            ))}
          </div>
        </aside>
        <div className="flex min-h-0 min-w-0 flex-1 flex-col bg-page-canvas">
          <div className="flex h-12 shrink-0 items-center justify-between border-b border-surface-border px-4 sm:px-5">
            <Skeleton width={120} height={16} />
            <div className="flex items-center gap-2 text-caption text-faint-foreground">
              <Skeleton width={76} height={24} radius={8} />
              <span>{checkingLabel}</span>
            </div>
          </div>
          <div className="mx-auto flex w-full max-w-[1280px] flex-1 flex-col gap-3 p-4 sm:p-5">
            <Skeleton width="100%" height={156} radius={12} />
            <div className="grid grid-cols-1 gap-3 lg:grid-cols-12">
              {(
                [
                  ["lg:col-span-7", [124, 196]],
                  ["lg:col-span-5", [160, 160]],
                ] as const
              ).map(([col, heights]) => (
                <div key={col} className={`space-y-3 ${col}`}>
                  {heights.map((h, i) => (
                    <Skeleton key={i} width="100%" height={h} radius={12} />
                  ))}
                </div>
              ))}
            </div>
          </div>
        </div>
      </Loading>
    );
  }

  if (auth.kind === "needs_token") {
    return (
      <Suspense
        fallback={
          <AuthGateShell>
            <Loading label={t("正在加载访问验证…", "Loading access verification…")} />
          </AuthGateShell>
        }
      >
        <TokenGate
          reason={auth.reason}
          problem={auth.problem}
          hasStoredToken={auth.hasStoredToken}
          onAuthenticated={handleAuthenticated}
          onClearStoredAndRetry={handleClearStoredAndRetry}
        />
      </Suspense>
    );
  }

  if (auth.kind === "forbidden") {
    return (
      <AuthStatusCard
        icon={<ShieldAlert size={18} className="shrink-0 text-destructive" />}
        title={t("服务端拒绝访问", "Access denied")}
      >
        <p className="mt-2.5 rounded-control bg-fail-tint px-3 py-2 text-caption break-words text-destructive">
          {auth.message === FORBIDDEN_HOST_OR_ORIGIN_MESSAGE
            ? t("HTTP 403 · 当前访问地址未获允许", "HTTP 403 · This address is not allowed")
            : auth.message}
        </p>
        <p className="mt-3 text-caption leading-relaxed text-faint-foreground">
          {t(
            "请确认访问地址正确；如经过反向代理，请检查其转发设置后重试。",
            "Check the address you opened; behind a reverse proxy, check its forwarding settings, then retry.",
          )}
        </p>
        <div className="mt-4">
          <button type="button" onClick={retryProbe} className={FULL_SUBTLE_BTN}>
            {t("重新检查", "Retry check")}
          </button>
        </div>
      </AuthStatusCard>
    );
  }

  if (auth.kind === "unreachable") {
    return (
      <AuthStatusCard
        icon={<WifiOff size={18} className="text-muted-foreground" />}
        title={t("无法连接 Spawn", "Cannot reach Spawn")}
      >
        <p className="mt-2.5 rounded-control bg-inset px-3 py-2 font-mono text-caption break-words text-muted-foreground">
          {auth.message}
        </p>
        <div className="mt-4 space-y-2.5">
          <button type="button" onClick={retryProbe} className={cx(BTN_PRIMARY, "h-11 w-full px-4 text-body")}>
            {t("重试连接", "Retry connection")}
          </button>
          {auth.hasStoredToken && (
            <button type="button" onClick={() => void handleClearStoredAndRetry()} className={FULL_SUBTLE_BTN}>
              {t("清除已保存的令牌并重试", "Clear saved token and retry")}
            </button>
          )}
        </div>
      </AuthStatusCard>
    );
  }

  return <DashboardShell hasStoredToken={auth.hasStoredToken} signingOut={signingOut} onSignOut={handleSignOut} />;
}

const subscribeLiveStatus = (onChange: () => void): (() => void) => {
  const unsub = live.subscribe((s) => {
    if (s.kind === "status") onChange();
  });
  return () => void unsub();
};
const liveStatus = (): LiveStatus => live.status;

function ServerStallBanner() {
  const { locale, t } = useLocale();
  const { serverStall } = useLinkHealth();
  if (!serverStall) return null;
  return (
    <div role="status" className="flex shrink-0 items-center gap-2 bg-wait-tint px-4 py-1.5 text-caption text-warning">
      <span className="min-w-0 flex-1 truncate">{serverStallNotice(serverStall, locale)}</span>
      <CloseBtn onClick={dismissServerStall} label={t("关闭", "Dismiss")} size={14} />
    </div>
  );
}

const SSE_LINK_STATE = {
  live: "connected",
  probing: "probing",
  retrying: "reconnecting",
} as const;

interface ShellAuth {
  authSession: AuthSessionInfo | null;
  authSessionPending: boolean;
  authSessionError: string | null;
  tokenRole: SessionRole;
  isReadOnly: boolean;
  readOnlyRef: ReturnType<typeof useLatestRef<boolean>>;
  sessionRefreshSeq: number;
  refresh: () => void;
}

function useShellAuth(hasStoredToken: boolean): ShellAuth {
  const [authSessionState, setAuthSessionState] = useState<{ epoch: number; info: AuthSessionInfo } | null>(null);
  const [authSessionPending, setAuthSessionPending] = useState(true);
  const [authSessionError, setAuthSessionError] = useState<string | null>(null);
  const [sessionRefreshSeq, setSessionRefreshSeq] = useState(0);
  const autoBindAttemptedForTokenRef = useRef<string | null>(null);
  const authSyncGenRef = useRef(0);
  const settledRef = useRef(false);
  const verifiedRef = useRef(false);
  const mountedRef = useMountedRef();
  const currentAuthEpoch = getAuthEpoch();
  const authSession =
    authSessionState !== null && authSessionState.epoch === currentAuthEpoch ? authSessionState.info : null;
  const baseRole = useMemo<SessionRole>(
    () => sessionRoleForVerifiedSession(authSession, getServeToken()),
    [authSession, hasStoredToken, sessionRefreshSeq, currentAuthEpoch],
  );
  const isReadOnly = authSessionError !== null || baseRole.kind === "viewer" || (authSession !== null && !authSession.can_mutate);
  const tokenRole = useMemo<SessionRole>(() => resolveSessionRole(baseRole, isReadOnly), [baseRole, isReadOnly]);
  const readOnlyRef = useLatestRef(isReadOnly);

  const refreshIdentity = useCallback(() => {
    verifiedRef.current = false;
    setAuthSessionState(null);
    if (!settledRef.current) setAuthSessionPending(true);
    setSessionRefreshSeq((n) => n + 1);
  }, []);
  const refreshBackground = useCallback(() => {
    setSessionRefreshSeq((n) => n + 1);
  }, []);

  useEffect(() => {
    const u1 = subscribeAuthEpoch(refreshIdentity);
    const u2 = subscribeAuthSync(() => {
      authSyncGenRef.current += 1;
      refreshIdentity();
    });
    return () => {
      u1();
      u2();
    };
  }, [refreshIdentity]);

  useEffect(() => {
    const onOnline = () => refreshBackground();
    const onVisible = () => {
      if (document.visibilityState === "visible") refreshBackground();
    };
    window.addEventListener("online", onOnline);
    document.addEventListener("visibilitychange", onVisible);
    return () => {
      window.removeEventListener("online", onOnline);
      document.removeEventListener("visibilitychange", onVisible);
    };
  }, [refreshBackground]);

  useEffect(() => {
    let cancelled = false, retryTimer: number | null = null, retries = 0;
    const lifecycle = new AbortController();
    const requestEpoch = getAuthEpoch(), requestSyncGen = authSyncGenRef.current;
    const stale = () =>
      cancelled ||
      lifecycle.signal.aborted ||
      getAuthEpoch() !== requestEpoch ||
      authSyncGenRef.current !== requestSyncGen;
    const scheduleSlowRetry = () => {
      if (retryTimer !== null) window.clearTimeout(retryTimer);
      retryTimer = window.setTimeout(() => {
        retryTimer = null;
        if (!stale()) void run();
      }, AUTH_SESSION_SLOW_RETRY_MS);
    };
    const retryOrSettle = (status: number, message: string, code?: string) => {
      const transient = status !== 401 && isTransientAuthSessionError(status, code);
      const delay = transient ? authSessionRetryDelayMs(retries) : null;
      if (delay === null) {
        settledRef.current = true;
        setAuthSessionPending(false);
        if (transient) {
          setAuthSessionError(message);
          if (!verifiedRef.current) setAuthSessionState(null);
          scheduleSlowRetry();
        } else {
          setAuthSessionError(null);
          verifiedRef.current = false;
          setAuthSessionState(null);
        }
        return;
      }
      retries += 1;
      retryTimer = window.setTimeout(() => {
        retryTimer = null;
        if (!stale()) void run();
      }, delay);
    };
    const run = async () => {
      const attempt = new AbortController();
      const abortAttempt = () => attempt.abort();
      lifecycle.signal.addEventListener("abort", abortAttempt);
      const timeout = window.setTimeout(abortAttempt, AUTH_SESSION_TIMEOUT_MS);
      const res = await fetchAuthSession(attempt.signal).catch(() => null);
      window.clearTimeout(timeout);
      lifecycle.signal.removeEventListener("abort", abortAttempt);
      if (stale()) return;
      if (!res) {
        return retryOrSettle(
          0,
          tr(getLocale(), "会话校验超时或网络异常", "Session check timed out or network failed"),
        );
      }
      if (!res.ok) return retryOrSettle(res.status, res.message || `HTTP ${res.status}`, res.code);
      retries = 0;
      settledRef.current = true;
      verifiedRef.current = true;
      setAuthSessionPending(false);
      setAuthSessionError(null);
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
        const epochBefore = getAuthEpoch(), syncBefore = authSyncGenRef.current;
        const bind = await bindCurrentDeviceCookie({ mint_new: false }, lifecycle.signal).catch(() => null);
        if (
          mountedRef.current &&
          shouldClearBearerAfterAutoBind(
            bind,
            currentBearer,
            getServeToken(),
            epochBefore,
            getAuthEpoch(),
            syncBefore,
            authSyncGenRef.current,
          )
        ) {
          setServeToken(null, { keepLive: true, advanceEpoch: false });
        }
      }
    };
    void run();
    return () => {
      cancelled = true;
      lifecycle.abort();
      if (retryTimer !== null) window.clearTimeout(retryTimer);
    };
  }, [hasStoredToken, sessionRefreshSeq, mountedRef]);

  return {
    authSession,
    authSessionPending,
    authSessionError,
    tokenRole,
    isReadOnly,
    readOnlyRef,
    sessionRefreshSeq,
    refresh: refreshBackground,
  };
}

const subscribeHash = (onChange: () => void): (() => void) => {
  window.addEventListener("hashchange", onChange);
  return () => window.removeEventListener("hashchange", onChange);
};
const currentHash = (): string => window.location.hash;

function DashboardShell(p: {
  hasStoredToken: boolean;
  signingOut: boolean;
  onSignOut: (options?: { revokeCurrent?: boolean }) => Promise<SignOutResult>;
}) {
  const { locale, t } = useLocale();
  const auth = useShellAuth(p.hasStoredToken);
  const route = routeFromHash(useSyncExternalStore(subscribeHash, currentHash, () => ""));
  const isPureTerminal = route.view === "terminal" || (route.view === "agents" && route.detail !== null);
  const backToSwarmOverview = useCallback(() => {
    window.location.hash = hashFor({ view: "agents", detail: null });
  }, []);
  if (isPureTerminal) {
    return (
      <div className="flex h-dvh w-full overflow-hidden bg-page-canvas text-label text-foreground">
        {auth.authSessionPending ? (
          <main data-terminal-auth-pending="" data-theme="dark" className="flex h-dvh w-full flex-col overflow-hidden bg-terminal text-terminal-foreground">
            <header className="flex min-h-11 shrink-0 items-center gap-2 border-b border-white/10 bg-black/25 px-3 sm:px-4">
              <button type="button" data-back-to-swarm="" data-mobile-back="" onClick={backToSwarmOverview} className={cx("sp-touch-hit inline-flex h-7 items-center gap-1.5 rounded-md border border-white/[0.14] bg-white/[0.05] px-2 text-caption leading-none whitespace-nowrap text-foreground hover:bg-white/[0.1] pointer-coarse:h-8", FOCUS_RING)}>← {t("返回", "Back")}</button>
              <span className="min-w-0 flex-1 truncate text-caption text-muted-foreground">{t("独立终端", "Terminal")}</span>
              {auth.authSessionError && (
                <span role="status" data-auth-session-degraded="" className="max-w-[45%] truncate text-micro text-warning">
                  {t("会话校验异常", "Session check failed")}
                </span>
              )}
            </header>
            <div className="flex min-h-0 min-w-0 w-full flex-1 items-center justify-center p-6"><Loading label={t("正在校验会话…", "Verifying session…")} /></div>
          </main>
        ) : (
          <RouteErrorBoundary resetKey={`terminal:${auth.sessionRefreshSeq}:${route.detail ?? ""}`}>
            <Suspense fallback={<PageFrame title={navLabel("terminal", locale)} />}>
              <StandaloneTerminalView key={route.detail ?? ""} address={route.detail} role={auth.tokenRole} onBackToConsole={backToSwarmOverview} />
            </Suspense>
          </RouteErrorBoundary>
        )}
      </div>
    );
  }
  return <DashboardShellBody {...p} auth={auth} />;
}

function DashboardShellBody(p: {
  hasStoredToken: boolean;
  signingOut: boolean;
  onSignOut: (options?: { revokeCurrent?: boolean }) => Promise<SignOutResult>;
  auth: ShellAuth;
}) {
  const { hasStoredToken, signingOut, onSignOut } = p;
  const { authSession, authSessionError, tokenRole, isReadOnly, readOnlyRef } = p.auth;
  const { locale, t } = useLocale();
  useEffect(() => {
    live.start();
    const unsubscribe = live.subscribe((signal) => {
      if (signal.kind === "ready" && signal.recent_stall) recordServerStall(signal.recent_stall);
      if (signal.kind !== "status") return;
      const { state: sseState, error: sseError, auth_epoch: sseAuthEpoch } = signal.status;
      if (sseState === "unauthorized") {
        if (sseAuthEpoch !== getAuthEpoch()) return;
        const epochBefore = getAuthEpoch();
        const syncBefore = getAuthSyncEpoch();
        reportUnauthorizedStatus(401);
        if (getAuthEpoch() === epochBefore && getAuthSyncEpoch() === syncBefore + 1) {
          updateSseLinkState("offline", sseError ?? "HTTP 401");
        }
        return;
      }
      updateSseLinkState(
        sseState in SSE_LINK_STATE ? SSE_LINK_STATE[sseState as keyof typeof SSE_LINK_STATE] : "connecting",
        sseState === "live" || sseState === "probing" ? null : sseError,
      );
    });
    return () => {
      unsubscribe();
      live.stop();
    };
  }, []);

  useEffect(() => scheduleIdlePrefetch(currentRoute().view), []);
  useEffect(() => {
    if (shouldSkipIdlePrefetch()) return;
    const timer = window.setTimeout(() => {
      void warmDomain("agents").catch(() => undefined);
      void warmDomain("hardware").catch(() => undefined);
    }, 1_500);
    return () => window.clearTimeout(timer);
  }, []);

  const [route, setRoute] = useState<Route>(currentRoute);
  const [routeContext, setRouteContext] = useState<RouteContext>(() =>
    routeContextFromHash(typeof window === "undefined" ? "" : window.location.hash),
  );
  const [activeProjectId, setActiveProjectId] = useState<number | null>(
    () => routeContextFromHash(typeof window === "undefined" ? "" : window.location.hash).missionId,
  );
  const [newChatOpen, setNewChatOpen] = useState(false);
  const [newChatMissionId, setNewChatMissionId] = useState<number | null>(null);
  const missionTarget = useMemo(
    () => ({ missionId: routeContext.missionId, taskId: routeContext.taskId }),
    [routeContext.missionId, routeContext.taskId],
  );
  const view = route.view;

  const overview = useStorePoll("overview", fetchOverview, view === "sessions" ? 3_000 : 15_000, {
    live: ["overview"],
    initial: peekOverview,
    enabled: view === "sessions",
  });
  const home = useHomePoll(view === "fleet" || view === "inbox" ? 5_000 : 15_000);
  const boardShown = view === "agents" || view === "show" || (view === "fleet" && route.detail !== null);
  const fleetPoll = useStorePoll("fleet", fetchFleet, boardShown || view === "inbox" ? 3_000 : 15_000, {
    live: ["fleet"],
    checked: true,
    initial: peekFleet,
    enabled: boardShown || view === "scorecard" || view === "inbox",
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
    () => fleetPoll.data && { ...fleetPoll.data, agents: markNeedsHuman(fleetPoll.data.agents, needs) },
    [fleetPoll.data, needs],
  );
  const fleet = useMemo<PollResult<Fleet>>(
    () => ({ data: fleetData, error: fleetPoll.error, checkedAt: fleetPoll.checkedAt }),
    [fleetData, fleetPoll.error, fleetPoll.checkedAt],
  );

  const swarmFleet = useMemo(
    () => ({
      agents: fleet.data?.agents ?? null,
      nodes: fleet.data?.nodes ?? null,
      error: fleet.error,
      checkedAt: fleet.checkedAt ?? null,
    }),
    [fleet],
  );

  const [pickedId, setPickedId] = useState<string | null>(null);
  const [railOpen, setRailOpen] = useState(false);
  const [masterOpen, setMasterOpen] = useState(false);
  const [masterContext, setMasterContext] = useState<MasterContext | undefined>(undefined);
  const [devicesOpen, setDevicesOpen] = useState(false);
  const [paletteOpen, setPaletteOpen] = useState(false);
  const paletteFocusRef = useRef<HTMLElement | null>(null);
  const closePalette = useCallback((restore: boolean) => {
    if (restore && paletteFocusRef.current?.isConnected) paletteFocusRef.current.focus();
    paletteFocusRef.current = null;
    setPaletteOpen(false);
  }, []);
  useEffect(() => {
    const mac = /Mac|iPhone|iPad/.test(navigator.platform);
    const open = (invoker = document.activeElement as HTMLElement | null) => {
      paletteFocusRef.current = invoker;
      setPaletteOpen(true);
    };
    const onKey = (e: KeyboardEvent) => {
      if (!isPaletteShortcut(e, (e.target as Element | null)?.closest?.(".xterm") != null, mac)) return;
      e.preventDefault();
      if (paletteOpen) closePalette(true);
      else open();
    };
    const onOpen = (e: Event) => open((e as CustomEvent<HTMLElement | null>).detail ?? undefined);
    window.addEventListener("keydown", onKey);
    if (!paletteOpen) window.addEventListener("spawn:command-palette", onOpen);
    return () => {
      window.removeEventListener("keydown", onKey);
      window.removeEventListener("spawn:command-palette", onOpen);
    };
  }, [paletteOpen, closePalette]);
  const openMaster = useCallback(() => {
    setMasterContext(undefined);
    setMasterOpen(true);
  }, []);
  const openDevices = useCallback(() => setDevicesOpen(true), []);
  const handleSidebarSignOut = useCallback(() => void onSignOut({ revokeCurrent: false }), [onSignOut]);

  useEffect(
    () =>
      subscribeMasterContext((ctx) => {
        if (!readOnlyRef.current) {
          setMasterContext(ctx);
          setMasterOpen(true);
        }
      }),
    [readOnlyRef],
  );

  const openNewChat = useCallback(
    (missionId?: number | null) => {
      if (readOnlyRef.current) return;
      setNewChatMissionId(
        missionId === undefined ? (routeContext.missionId ?? activeProjectId) : missionId,
      );
      setNewChatOpen(true);
    },
    [routeContext.missionId, activeProjectId, readOnlyRef],
  );
  const canSignOut = hasStoredToken || Boolean(authSession?.cookie_bound);
  const canListDevices = Boolean(authSession?.can_mutate);
  useEffect(() => {
    registerDataWarmers({
      devices: canListDevices
        ? () => LOADERS.devices().then((m) => m.warmDevices(authSession))
        : undefined,
    });
  }, [authSession, canListDevices]);

  const navigateHash = useCallback((nextHash: string, replace = false) => {
    const nextRoute = routeFromHash(nextHash);
    const nextCtx = routeContextFromHash(nextHash);
    const canonical = hashFor(nextRoute, nextHash);
    setRoute(nextRoute);
    setRouteContext(nextCtx);
    if (nextCtx.missionId !== null) setActiveProjectId(nextCtx.missionId);
    if (typeof window !== "undefined" && window.location.hash !== canonical) {
      if (replace) window.history.replaceState(null, "", canonical);
      else window.location.hash = canonical;
    }
  }, []);
  const navigateRoute = useCallback(
    (nextRoute: Route, ctx?: Partial<RouteContext>, replace = false) => {
      const base = hashFor(nextRoute);
      navigateHash(ctx ? withRouteContext(base, ctx) : base, replace);
    },
    [navigateHash],
  );
  const selectAgentAddress = useCallback(
    (agent: string | null) => {
      if (routeFromHash(window.location.hash).view === "agents") {
        navigateRoute({ view: "agents", detail: agent }, routeContext);
      }
    },
    [navigateRoute, routeContext],
  );

  const fullMissionsView = view === "missions" || view === "automation" || view === "inbox";
  const missionsInitial = useCallback(
    () => (fullMissionsView ? (peekMissions() ?? peekMissionsSummary()) : (peekMissionsSummary() ?? peekMissions())),
    [fullMissionsView],
  );
  const missions = useStorePoll<Missions>(
    fullMissionsView ? "missions" : "missions:summary",
    fullMissionsView ? fetchMissions : fetchMissionsSummary,
    fullMissionsView ? 5_000 : 15_000,
    {
      live: ["missions"],
      checked: true,
      initial: missionsInitial,
      enabled:
        fullMissionsView ||
        view === "settings" ||
        view === "scorecard" ||
        view === "cost" ||
        view === "grading" ||
        view === "sessions" ||
        newChatOpen ||
        routeContext.missionId !== null ||
        boardShown,
    },
  );
  const context = useMemo(() => fleetContext(missions.data), [missions.data]);
  const pollNames = useMemo(() => agentNames(fleetPoll.data?.agents ?? [], context), [fleetPoll.data, context]);
  const streamStatus = useSyncExternalStore(subscribeLiveStatus, liveStatus, liveStatus);
  const transport = useMemo(() => transportHealth(streamStatus), [streamStatus]);
  const humanCount = useMemo(
    () => ({ count: home.data?.action_required.act_count ?? 0, error: home.data ? null : home.error }),
    [home.data, home.error],
  );

  useAttentionAlerts(humanCount.count, home.data?.action_required.items ?? null, (item: HomeActionItem) => {
    const to = actionDestination(item);
    return {
      title: subjectWords(item, locale, Date.now()).title,
      href: to?.kind === "hash" ? to.href : hashFor({ view: "inbox", detail: item.key }),
    };
  });

  const projectCtx = useMemo(() => (activeProjectId !== null ? { missionId: activeProjectId } : undefined), [activeProjectId]);
  const go = useCallback(
    (v: View, detail: string | null = null, ctx?: Partial<RouteContext>) =>
      navigateRoute({ view: v, detail }, ctx),
    [navigateRoute],
  );
  const setView = useCallback((next: View) => go(next, null, next === "missions" ? projectCtx : undefined), [projectCtx, go]);
  const selectMissionInProjects = useCallback(
    (missionId: number | null) => {
      setActiveProjectId(missionId);
      go("missions", null, missionId !== null ? { missionId } : undefined);
    },
    [go],
  );
  const selectTaskInProjects = useCallback(
    (missionId: number, taskId: number) => {
      setActiveProjectId(missionId);
      go("missions", null, { missionId, taskId });
    },
    [go],
  );
  const showAgents = useCallback(() => go("agents"), [go]);
  const showMissions = useCallback(() => setView("missions"), [setView]);
  const showHardware = useCallback((node?: string | null) => go("hardware", node ?? null), [go]);
  const setCoverage = useCallback((open: boolean) => go("features", open ? "coverage" : null, projectCtx), [projectCtx, go]);
  const selectFleetAgent = useCallback((agent: string | null) => go("fleet", agent), [go]);
  const openInbox = useCallback((itemKey?: string | null) => go("inbox", itemKey ?? null), [go]);
  const backToHome = useCallback(() => go("fleet", null), [go]);

  useEffect(() => {
    const syncFromLocation = (updateState: boolean) => {
      const raw = window.location.hash;
      const parsed = routeFromHash(raw);
      if (updateState) {
        const ctx = routeContextFromHash(raw);
        setRoute(parsed);
        setRouteContext(ctx);
        if (ctx.missionId !== null) setActiveProjectId(ctx.missionId);
      }
      const canonical = hashFor(parsed, raw);
      if (raw !== canonical) window.history.replaceState(null, "", canonical);
    };
    syncFromLocation(false);
    const onHashChange = () => syncFromLocation(true);
    window.addEventListener("hashchange", onHashChange);
    return () => window.removeEventListener("hashchange", onHashChange);
  }, []);

  const selectSession = useCallback(
    (sessionId: string) => {
      setPickedId(sessionId);
      navigateRoute({ view: "sessions", detail: sessionId });
    },
    [navigateRoute],
  );
  const resolveTakeoverHash = useCallback(
    (sid: string, missionId: number | null, taskId: number | null, from: string): string => {
      const liveAddr =
        peekGlobalAgents()?.agents.find(
          (e) => e.state.state === "live" && e.origin.kind === "spawn_managed" && e.origin.owner_session === sid,
        )?.address ?? null;
      return withRouteContext(
        liveAddr ? hashFor({ view: "agents", detail: liveAddr }) : hashFor({ view: "fleet", detail: sid }),
        { missionId, taskId, from },
      );
    },
    [],
  );

  const routedId = route.view === "sessions" ? route.detail : null;
  useEffect(() => {
    if (routedId !== null) setPickedId(routedId);
  }, [routedId]);
  const selectedId = routedId ?? pickedId ?? overview.data?.sessions[0]?.session_id ?? null;
  const sessionKey = `session:${selectedId ?? "none"}`;
  const loadSession = useCallback(
    (signal: AbortSignal): Promise<SessionTail | null> =>
      selectedId === null ? Promise.resolve(null) : fetchSessionTail(selectedId, PAGE_EVENTS, signal),
    [selectedId],
  );
  const session = useStorePoll<SessionTail | null>(sessionKey, loadSession, 2_000, {
    enabled: view === "sessions" && selectedId !== null,
  });
  const detail = session.data?.session_id === selectedId ? session.data : null;
  const summary = overview.data?.sessions.find((e) => e.session_id === selectedId) ?? null;
  const sessionId = detail?.session_id ?? selectedId;

  if (view === "push") return (
    <div className="h-dvh w-full overflow-auto bg-page-canvas text-foreground">
      <RouteErrorBoundary resetKey="push">
        <Suspense fallback={null}>
          <PushCardView readOnly={isReadOnly} />
        </Suspense>
      </RouteErrorBoundary>
    </div>
  );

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

  const homeHasOpsCta =
    view === "fleet" &&
    Boolean(
      home.data?.system_status.reasons.some(isOpsReason) ||
      (home.data?.system_status.ops_handling?.length ?? 0) > 0,
    );
  const navProps = {
    view,
    transport,
    attention: humanCount,
    demoteMasterPrimary: homeHasOpsCta,
    onNavigate: setView,
    onOpenMaster: isReadOnly ? undefined : openMaster,
    onOpenDevices: openDevices,
    deviceLabel: authSession?.device?.label ?? null,
    readOnly: isReadOnly,
    onSignOut: canSignOut ? handleSidebarSignOut : undefined,
  };
  const makeTab = (
    id: string,
    zh: string,
    en: string,
    target: Route,
    active: boolean,
    ctx?: Partial<RouteContext>,
    badge?: number | null,
    shortZh?: string,
    shortEn?: string,
  ) => ({
    id,
    label: t(zh, en),
    shortLabel: shortZh || shortEn ? t(shortZh ?? zh, shortEn ?? en) : undefined,
    href: ctx ? withRouteContext(hashFor(target), ctx) : hashFor(target),
    active,
    badge,
    onSelect: () => navigateRoute(target, ctx),
  });
  const newChatBtn = (testId: string, zh: string, en: string, cls: string, missionId: number | null) =>
    isReadOnly ? undefined : (
      <button
        type="button"
        data-testid={testId}
        onClick={() => openNewChat(missionId)}
        className={cx(cls, "sp-touch-hit h-8 pointer-coarse:h-9", FOCUS_RING)}
      >
        <MessageSquarePlus size={13} aria-hidden="true" />
        {t(zh, en)}
      </button>
    );
  const focusedProjectId = projectsNewRequestMissionId(
    view,
    missions.data?.missions,
    routeContext,
    activeProjectId,
  );
  const primaryEntry = primaryEntryOf(view);
  const subnavConfig =
    primaryEntry === "home"
      ? {
          label: t("首页分区", "Home sections"),
          tabs: [
            makeTab("fleet", "系统总览", "Overview", { view: "fleet", detail: null }, view === "fleet", undefined, undefined, "总览", "Overview"),
            makeTab("inbox", "待处理中心", "Action Inbox", { view: "inbox", detail: null }, view === "inbox", undefined, humanCount.count, "待办", "Inbox"),
            makeTab("graft", "Graft 监控", "Graft Monitor", { view: "graft", detail: null }, view === "graft", undefined, undefined, "Graft", "Graft"),
          ],
          trailing: <LinkHealthBadge compact />,
        }
      : primaryEntry === "projects"
      ? {
          label: t("项目分区", "Project sections"),
          tabs: [
            makeTab("missions", "任务与进展", "Tasks & Progress", { view: "missions", detail: null }, view === "missions", projectCtx),
            makeTab("features", "能力与证据", "Capabilities & Evidence", { view: "features", detail: null }, view === "features", projectCtx),
          ],
          trailing: newChatBtn(
            "projects-new-chat",
            "下需求",
            "New request",
            cx(BTN_SUBTLE, "gap-1.5 bg-inset text-foreground"),
            focusedProjectId,
          ),
        }
      : primaryEntry === "agents"
        ? {
            label: t("代理分区", "Agent sections"),
            tabs: [
              makeTab("agents", "实时对话与终端", "Live & Terminal", { view: "agents", detail: null }, view === "agents"),
              makeTab("sessions", "会话与调用链", "Sessions & Traces", { view: "sessions", detail: null }, view === "sessions"),
            ],
            trailing: newChatBtn(
              "chat-new-button",
              "新建对话",
              "New chat",
              view === "sessions" ? cx(BTN_SUBTLE, "gap-1.5 bg-inset text-foreground") : BTN_PRIMARY,
              routeContext.missionId ?? activeProjectId,
            ),
          }
        : primaryEntry === "observe"
          ? {
              label: t("观测分区", "Observe sections"),
              tabs: [
                makeTab("hardware", "硬件", "Hardware", { view: "hardware", detail: null }, view === "hardware", undefined, undefined, "硬件", "Nodes"),
                makeTab("scorecard", "系统评分卡", "Scorecard", { view: "scorecard", detail: null }, view === "scorecard", undefined, undefined, "评分卡", "Score"),
                makeTab("grading", "评估与路由", "Evaluator", { view: "grading", detail: null }, view === "grading", undefined, undefined, "评估", "Eval"),
                makeTab("cost", "费用", "Cost", { view: "cost", detail: null }, view === "cost"),
                makeTab("automation", "自动化", "Automation", { view: "automation", detail: null }, view === "automation"),
              ],
            }
          : primaryEntry === "settings"
            ? {
                label: t("设置分区", "Settings sections"),
                tabs: [
                  makeTab("subscriptions", "订阅", "Subscriptions", { view: "settings", detail: "subscriptions" }, view === "settings" && route.detail !== "policies", undefined, undefined, "订阅", "Subs"),
                  makeTab("policies", "策略与访问", "Policies & Access", { view: "settings", detail: "policies" }, view === "settings" && route.detail === "policies", undefined, undefined, "策略", "Policies"),
                ],
              }
            : null;

  return (
    <div className="flex h-dvh w-full flex-col overflow-hidden bg-app-shell text-label text-foreground md:flex-row">
      <MobileNav {...navProps} />
      <Sidebar {...navProps} />
      {paletteOpen && (
        <RouteErrorBoundary resetKey="command-palette">
          <Suspense fallback={null}>
            <CommandPalette
              onClose={closePalette}
              data={{
                agents: fleetPoll.data?.agents ?? [],
                names: pollNames,
                terminals: peekGlobalAgents,
                missions: missions.data?.missions ?? [],
                nodes: home.data?.cluster.nodes ?? [],
                onOpenMaster: isReadOnly ? undefined : openMaster,
                onOpenDevices: openDevices,
              }}
            />
          </Suspense>
        </RouteErrorBoundary>
      )}

      <div className="flex min-h-0 min-w-0 flex-1 flex-col">
        <ServerStallBanner />
        {authSessionError && (
          <div role="status" data-auth-session-degraded="" className="flex shrink-0 items-center gap-2 bg-wait-tint px-4 py-1.5 text-caption text-warning">
            <span className="min-w-0 flex-1 truncate">
              {t("会话校验暂不可用，当前按只读方式运行并后台重试：", "Session verification unavailable; running read-only while retrying: ")}
              {authSessionError}
            </span>
          </div>
        )}
        {subnavConfig && <WorkspaceSubnav {...subnavConfig} />}
        {view !== "missions" && view !== "fleet" && view !== "inbox" && (
          <ProjectContextBar
            context={routeContext}
            missions={missions.data?.missions ?? []}
            onNavigateHash={navigateHash}
          />
        )}
        {view === "fleet" ? (
          <RouteErrorBoundary resetKey={`fleet:${route.detail ?? ""}`}>
            <Suspense fallback={<PageFrame title={navLabel("fleet", locale)} />}>
              <FleetView
                home={home}
                fleet={fleet}
                context={context}
                readOnly={isReadOnly}
                role={tokenRole}
                onShowMissions={showMissions}
                onOpenMission={selectMissionInProjects}
                onOpenTask={selectTaskInProjects}
                onOpenNewTask={isReadOnly ? undefined : openNewChat}
                onOpenInbox={openInbox}
                onShowAgents={showAgents}
                onOpenMaster={isReadOnly ? undefined : openMaster}
                onShowHardware={showHardware}
                selectedId={route.detail}
                onSelect={selectFleetAgent}
                onOpenTimeline={selectSession}
              />
            </Suspense>
          </RouteErrorBoundary>
        ) : (
          <RouteErrorBoundary resetKey={view === "features" ? view : `${view}:${route.detail ?? ""}`}>
            <Suspense fallback={<PageFrame title={navLabel(view, locale)} />}>
              {view === "inbox" ? (
                <InboxView
                  items={home.data?.action_required.items ?? []}
                  agents={home.data?.agents.items ?? []}
                  actCount={home.data?.action_required.act_count ?? 0}
                  error={home.error}
                  home={home.data}
                  fleet={fleet}
                  missions={missions}
                  readOnly={isReadOnly}
                  selectedKey={route.detail}
                  onSelectKey={openInbox}
                  onOpenAgent={selectFleetAgent}
                  onOpenTimeline={selectSession}
                  onOpenMission={selectMissionInProjects}
                  onOpenTask={selectTaskInProjects}
                  onBackToHome={backToHome}
                />
              ) : view === "graft" ? (
                <GraftMonitorView />
              ) : view === "agents" ? (
                <AgentsConsoleView
                  role={tokenRole}
                  onSelectAddress={selectAgentAddress}
                  fleet={swarmFleet}
                  onOpenAgent={selectFleetAgent}
                  initialAgents={peekGlobalAgents()}
                  residents={missions.data?.residents}
                  missions={missions.data?.missions}
                  liveResidents={home.data?.always_on.residents}
                  onOpenMission={selectMissionInProjects}
                  health={fleet.data?.health ?? null}
                />
              ) : view === "missions" ? (
                <MissionsView
                  missions={missions}
                  target={missionTarget}
                  readOnly={isReadOnly}
                  onSelectMission={selectMissionInProjects}
                  onOpenNewTask={isReadOnly ? undefined : openNewChat}
                  resolveTakeoverHash={resolveTakeoverHash}
                  onNavigateHash={navigateHash}
                />
              ) : view === "automation" ? (
                <AutomationView
                  missions={missions}
                  home={home}
                  readOnly={isReadOnly}
                  onNavigateHash={navigateHash}
                  onOpenNewTask={isReadOnly ? undefined : () => openNewChat(activeProjectId)}
                />
              ) : view === "settings" && route.detail !== "policies" ? (
                <SubscriptionsView />
              ) : view === "settings" ? (
                <SettingsView
                  missions={missions}
                  authSession={authSession}
                  readOnly={isReadOnly}
                  onOpenDevices={openDevices}
                  onNavigateHash={navigateHash}
                />
              ) : view === "grading" ? (
                <GradingView initialMissionId={routeContext.missionId} initialTaskId={routeContext.taskId} onNavigateHash={navigateHash} />
              ) : view === "features" ? (
                <FeatureMapView
                  onOpenSession={selectSession}
                  coverage={route.detail === "coverage"}
                  onCoverageChange={setCoverage}
                  initialMissionId={routeContext.missionId ?? activeProjectId}
                  readOnly={isReadOnly}
                />
              ) : view === "scorecard" ? (
                <ScorecardView
                  missions={missions.data}
                  health={fleetPoll.data?.health ?? null}
                  initialMissionId={routeContext.missionId}
                  initialFeatureId={route.detail}
                  onNavigateHash={navigateHash}
                />
              ) : view === "cost" ? (
                <CostView initialMissionId={routeContext.missionId} onNavigateHash={navigateHash} />
              ) : view === "hardware" ? (
                <HardwareView initialNode={route.detail} onSelectNode={showHardware} readOnly={isReadOnly} />
              ) : view === "show" ? (
                <ShowView fleet={fleet} present={false} />
              ) : (
                <SessionsView
                  sessions={overview.data?.sessions ?? []}
                  detail={detail}
                  sessionError={session.error}
                  freshness={detail?.freshness ?? null}
                  error={overview.error ?? session.error}
                  agentId={detail?.agent_id || summary?.agent_id || null}
                  sessionId={sessionId}
                  sessionName={sessionId ? (pollNames.get(sessionId) ?? null) : null}
                  rsi={overview.data?.rsi ?? null}
                  observation={summary?.observation ?? null}
                  selectedId={selectedId}
                  pollNames={pollNames}
                  railOpen={railOpen}
                  readOnly={isReadOnly}
                  onSelectSession={selectSession}
                  onSetRailOpen={setRailOpen}
                />
              )}
            </Suspense>
          </RouteErrorBoundary>
        )}
      </div>

      {newChatOpen && !isReadOnly && (
        <RouteErrorBoundary resetKey="new-chat-dialog">
          <Suspense fallback={null}>
            <NewChatDialog
              missions={missions.data?.missions ?? []}
              initialMissionId={newChatMissionId}
              role={tokenRole}
              onClose={() => setNewChatOpen(false)}
            />
          </Suspense>
        </RouteErrorBoundary>
      )}
      {masterOpen && !isReadOnly && (
        <LazyDrawer
          resetKey="master-drawer"
          width="max-w-xl"
          title={t("向主控发消息", "Message Master")}
          onClose={() => setMasterOpen(false)}
        >
          <MasterDrawer
            onClose={() => setMasterOpen(false)}
            context={masterContext}
            onClearContext={() => setMasterContext(undefined)}
            authSession={authSession}
            readOnly={isReadOnly}
            role={tokenRole}
          />
        </LazyDrawer>
      )}
      {devicesOpen && (
        <LazyDrawer
          resetKey="device-auth-modal"
          width="max-w-2xl"
          title={t("设备与访问", "Devices & access")}
          onClose={() => setDevicesOpen(false)}
        >
          <DeviceAuthModal
            session={authSession}
            hasStoredToken={hasStoredToken}
            appSigningOut={signingOut}
            readOnly={isReadOnly}
            onClose={() => setDevicesOpen(false)}
            onSessionChanged={p.auth.refresh}
            onSignOut={onSignOut}
          />
        </LazyDrawer>
      )}
    </div>
  );
}
