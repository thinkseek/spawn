import { Orbit, ShieldAlert, WifiOff } from "lucide-react";
import { Suspense, useCallback, useEffect, useMemo, useRef, useState } from "react";

import {
  bindCurrentDeviceCookie,
  fetchActiveAlerts,
  fetchApprovals,
  fetchAttention,
  fetchAuthSession,
  fetchOverview,
  fetchSessionTail,
  getInitialTokenProblem,
  getServeToken,
  live,
  logoutCurrentDevice,
  peekActiveAlerts,
  peekApi,
  peekAttention,
  peekOverview,
  probeAuth,
  setServeToken,
  subscribeAuthEpoch,
  subscribeAuthSync,
  usePoll,
  type AuthSessionInfo,
} from "./api";
import { PAGE_EVENTS } from "./sessionWindow";
import type { PollResult, SessionTail } from "./api";
import { actionCount, mergeActions } from "./approvals";
import { markNeedsHuman, needsHuman } from "./attention";
import { RouteErrorBoundary, retryableLazy } from "./components/RouteErrorBoundary";
import { MobileNav, LocaleSwitch, Sidebar, ThemeSwitch } from "./components/Sidebar";
import { TokenGate } from "./components/TokenGate";
import { isDeviceTokenFormat, sessionRoleFromAuthSession } from "./deviceAuth";
import {
  FORBIDDEN_HOST_OR_ORIGIN_MESSAGE,
  authStateFromProbe,
  authStateOnUnauthorized,
  isAbortError,
  type AuthGateState,
  type SessionRole,
} from "./token";
import { FleetView } from "./components/fleet/FleetView";
import { DrawerFrame, PageFrame, tr, useLocale, useNow } from "./components/ui";
import { getLocale, navLabel } from "./i18n";
import type { Fleet } from "./fleet";
import { fetchFleet, peekFleet } from "./fleet";
import type { Missions } from "./missions";
import { fetchMissions, fetchMissionsSummary, normalizeMissions } from "./missions";
import { hashFor, routeFromHash, type NavView, type Route } from "./navigation";
import { fleetContext, missingAlwaysOn } from "./ordering";
import { actionableHomeNeeds, agentNames, needsYou } from "./home";
import { registerDataWarmers, registerRouteLoaders, scheduleIdlePrefetch } from "./routePrefetch";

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
  const mounted = useRef(true);

  useEffect(() => {
    mounted.current = true;
    return () => {
      mounted.current = false;
    };
  }, []);

  const dropToGate = useCallback(() => {
    live.stop();
    setAuth(authStateOnUnauthorized(getServeToken() !== null, getInitialTokenProblem()));
  }, []);

  const handleAuthenticated = useCallback(() => {
    setAuth({ kind: "authenticated", hasStoredToken: getServeToken() !== null });
  }, []);

  const handleSignOut = useCallback(() => {
    live.stop();
    void logoutCurrentDevice({ revoke_current: false })
      .catch(() => undefined)
      .finally(() => {
        if (!mounted.current) return;
        setServeToken(null);
        setAuth({
          kind: "needs_token",
          reason: "missing_token",
          problem: null,
          hasStoredToken: false,
        });
      });
  }, []);

  const handleClearStoredAndRetry = useCallback(async (): Promise<boolean> => {
    await logoutCurrentDevice({ revoke_current: false }).catch(() => undefined);
    setServeToken(null);
    const result = await probeAuth();
    if (!mounted.current) return result.kind === "needs_token";
    setAuth(authStateFromProbe(result, getServeToken() !== null, getInitialTokenProblem()));
    return result.kind === "needs_token";
  }, []);

  const retryProbe = useCallback(() => {
    setAuth({ kind: "checking" });
    setProbeSeq((seq) => seq + 1);
  }, []);

  useEffect(() => {
    const controller = new AbortController();
    void probeAuth(controller.signal)
      .then((result) => {
        if (controller.signal.aborted || !mounted.current) return;
        setAuth(authStateFromProbe(result, getServeToken() !== null, getInitialTokenProblem()));
      })
      .catch((cause: unknown) => {
        if (isAbortError(cause) || controller.signal.aborted || !mounted.current) return;
        setAuth({
          kind: "unreachable",
          message: cause instanceof Error ? cause.message : tr(getLocale(), "无法连接到服务端", "Cannot reach the server"),
          hasStoredToken: getServeToken() !== null,
        });
      });
    return () => controller.abort();
  }, [probeSeq]);

  useEffect(() => {
    const controller = new AbortController();
    const unsubscribe = subscribeAuthSync((event) => {
      if (event.kind === "unauthorized") {
        dropToGate();
        return;
      }
      if (event.kind === "signed_out") {
        live.stop();
        setAuth({
          kind: "needs_token",
          reason: "missing_token",
          problem: null,
          hasStoredToken: false,
        });
        return;
      }
      void probeAuth(controller.signal)
        .then((result) => {
          if (controller.signal.aborted || !mounted.current) return;
          const next = authStateFromProbe(result, getServeToken() !== null, getInitialTokenProblem());
          setAuth((current) =>
            current.kind === "authenticated" && next.kind === "authenticated" ? current : next,
          );
        })
        .catch((cause: unknown) => {
          if (isAbortError(cause) || controller.signal.aborted || !mounted.current) return;
          setAuth({
            kind: "unreachable",
            message: cause instanceof Error ? cause.message : tr(getLocale(), "无法连接到服务端", "Cannot reach the server"),
            hasStoredToken: getServeToken() !== null,
          });
        });
    });
    return () => {
      controller.abort();
      unsubscribe();
    };
  }, [dropToGate]);

  if (auth.kind === "checking") {
    return (
      <div className="grid h-dvh w-full place-items-center bg-page-canvas text-caption text-faint-foreground">
        <div className="flex items-center gap-2.5">
          <Orbit size={16} className="animate-spin text-muted-foreground" />
          <span>{tr(locale, "正在连接 Spawn…", "Connecting to Spawn…")}</span>
        </div>
      </div>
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
      onUnauthorized={dropToGate}
      onSignOut={handleSignOut}
    />
  );
}

function DashboardShell({
  hasStoredToken,
  onUnauthorized,
  onSignOut,
}: {
  hasStoredToken: boolean;
  onUnauthorized: () => void;
  onSignOut: () => void;
}) {
  const { locale } = useLocale();
  // The live log (stream.ts, shared among tabs): every poll that names a
  // topic reads again when an event of it arrives, and polls slower while
  // the stream is live.
  useEffect(() => {
    live.start();
    const unsubscribe = live.subscribe((signal) => {
      if (signal.kind === "status" && signal.status.state === "unauthorized") {
        onUnauthorized();
      }
    });
    return () => {
      unsubscribe();
      live.stop();
    };
  }, [onUnauthorized]);
  useEffect(() => {
    return scheduleIdlePrefetch(currentRoute().view);
  }, []);
  const [route, setRoute] = useState<Route>(currentRoute);
  const view = route.view;
  const overview = usePoll(
    "overview",
    fetchOverview,
    view === "sessions" ? 3_000 : 15_000,
    {
      live: ["overview"],
      initial: peekOverview,
    },
  );
  // Both polled in every view: the sidebar shows what is escalated, which is
  // the dispatcher's view (/api/attention), never a judge's flag. Views that
  // show the board read every few seconds; the others only keep the badge
  // true, so they read 5x slower, and the live stream's events still read
  // at once.
  const boardShown = view === "fleet" || view === "agents" || view === "show";
  const fleetPoll = usePoll("fleet", fetchFleet, boardShown ? 3_000 : 15_000, {
    live: ["fleet"],
    checked: true,
    initial: peekFleet,
  });
  const attention = usePoll("attention", fetchAttention, boardShown ? 3_000 : 15_000, {
    live: ["attention"],
    initial: peekAttention,
  });
  // The open alerts: Home's "Needs you" (and so the badge) folds them in.
  const alerts = usePoll("alerts:active", fetchActiveAlerts, boardShown ? 5_000 : 25_000, {
    live: ["alerts"],
    initial: peekActiveAlerts,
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
  const [authSession, setAuthSession] = useState<AuthSessionInfo | null>(null);
  const [sessionRefreshSeq, setSessionRefreshSeq] = useState(0);
  const [masterOpen, setMasterOpen] = useState(false);
  const [devicesOpen, setDevicesOpen] = useState(false);
  const openMaster = useCallback(() => setMasterOpen(true), []);
  const openDevices = useCallback(() => setDevicesOpen(true), []);
  const autoBindAttemptedForTokenRef = useRef<string | null>(null);

  useEffect(() => {
    const bump = () => setSessionRefreshSeq((n) => n + 1);
    const unsubEpoch = subscribeAuthEpoch(bump);
    const unsubSync = subscribeAuthSync(bump);
    return () => {
      unsubEpoch();
      unsubSync();
    };
  }, []);

  useEffect(() => {
    let cancelled = false;
    const controller = new AbortController();
    const loadSession = async () => {
      const res = await fetchAuthSession(controller.signal).catch(() => null);
      if (cancelled || controller.signal.aborted || !res || !res.ok) return;
      setAuthSession(res.data);

      const currentBearer = getServeToken();
      if (
        res.data.authenticated &&
        !res.data.cookie_bound &&
        currentBearer &&
        isDeviceTokenFormat(currentBearer) &&
        autoBindAttemptedForTokenRef.current !== currentBearer
      ) {
        autoBindAttemptedForTokenRef.current = currentBearer;
        const bind = await bindCurrentDeviceCookie({ mint_new: false }, controller.signal).catch(
          () => null,
        );
        if (cancelled || controller.signal.aborted || !bind) return;
        // Only once the browser has sent the cookie back: a browser that
        // keeps none goes on with its saved device token.
        if (bind.kind === "bound") {
          setServeToken(null, { keepLive: true });
          setSessionRefreshSeq((n) => n + 1);
        }
      }
    };

    void loadSession();
    return () => {
      cancelled = true;
      controller.abort();
    };
  }, [hasStoredToken, sessionRefreshSeq]);

  const tokenRole = useMemo<SessionRole>(
    () => sessionRoleFromAuthSession(authSession, getServeToken()),
    [authSession, hasStoredToken, sessionRefreshSeq],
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
  // Polled in every view too: summary board outside `/missions` avoids multi-hundred-KB polling.
  const missionsKey = view === "missions" ? "missions" : "missions:summary";
  const fetchMissionsForView = view === "missions" ? fetchMissions : fetchMissionsSummary;
  const missionsInitial = useCallback(
    () =>
      view === "missions"
        ? (peekMissions() ?? peekMissionsSummary())
        : (peekMissionsSummary() ?? peekMissions()),
    [view],
  );
  const missions = usePoll<Missions>(
    missionsKey,
    fetchMissionsForView,
    view === "missions" ? 5_000 : 15_000,
    { live: ["missions"], checked: true, initial: missionsInitial },
  );
  const context = useMemo(() => fleetContext(missions.data), [missions.data]);
  // The Home badge counts what needs the owner's action: the home page's
  // "Needs you" items to act on, nothing it only reports.
  const missing = useMemo(
    () => missingAlwaysOn(fleetPoll.data?.agents ?? [], context),
    [fleetPoll.data, context],
  );
  // "Needs you" is computed here, once: the Home card lists these items and
  // the Home badge counts their actions, so the two never disagree.
  // To the minute: a hold's expiry moves once a minute, not each render.
  const minute = useNow(60_000);
  // One name per agent (design §4.5), unique across the board.
  const pollNames = useMemo(() => agentNames(fleetPoll.data?.agents ?? [], context), [fleetPoll.data, context]);
  const needItems = useMemo(
    () =>
      needsYou({
        attention: attention.data,
        missions: missions.data,
        alerts: alerts.data,
        agents: fleetPoll.data?.agents ?? null,
        health: fleetPoll.data?.health ?? null,
        missingAlwaysOn: missing.length,
        now: minute,
        locale,
        nameOf: (session) => pollNames.get(session) ?? null,
      }),
    [attention.data, missions.data, alerts.data, fleetPoll.data, missing, minute, locale, pollNames],
  );
  const homeNeeds = useMemo(() => actionableHomeNeeds(needItems), [needItems]);
  // The approvals queue, read once here: Home's Action Required card shows it
  // folded with the needs, and the badge counts the same folded list.
  const approvals = usePoll("approvals", fetchApprovals, boardShown ? 10_000 : 30_000, { live: ["approvals"] });
  const humanCount = useMemo(
    () => ({
      count: actionCount(mergeActions(homeNeeds, approvals.data?.items ?? [])),
      error: attention.data ? null : attention.error,
    }),
    [homeNeeds, approvals.data, attention.data, attention.error],
  );
  const setView = useCallback((next: View) => setRoute({ view: next, detail: null }), []);
  const showAgents = useCallback(() => setView("agents"), [setView]);
  const showMissions = useCallback(() => setView("missions"), [setView]);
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
    const onHash = () => setRoute(currentRoute());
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

  // The session poll runs only in the Sessions view.
  const sessionKey = view === "sessions" ? (selectedId ?? "none") : "hidden";
  const session = usePoll<SessionTail | null>(sessionKey, (signal) =>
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

  return (
    <div className="flex h-dvh w-full flex-col overflow-hidden bg-app-shell text-label text-foreground md:flex-row">
      <MobileNav
        view={view}
        error={overview.error}
        attention={humanCount}
        onNavigate={setView}
        onOpenMaster={openMaster}
        onOpenDevices={openDevices}
        deviceLabel={authSession?.device?.label ?? null}
        onSignOut={canSignOut ? onSignOut : undefined}
      />
      <Sidebar
        view={view}
        error={overview.error}
        attention={humanCount}
        onNavigate={setView}
        onOpenMaster={openMaster}
        onOpenDevices={openDevices}
        deviceLabel={authSession?.device?.label ?? null}
        onSignOut={canSignOut ? onSignOut : undefined}
      />

      <div className="flex min-h-0 min-w-0 flex-1 flex-col">
      {view === "fleet" ? (
        <FleetView
          fleet={fleet}
          attention={attention}
          context={context}
          missions={missions.data}
          actionableNeeds={homeNeeds}
          approvals={approvals}
          onShowMissions={showMissions}
          onShowAgents={showAgents}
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
            />
          ) : view === "missions" ? (
            <MissionsView missions={missions} />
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
            <HardwareView />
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
            <MasterDrawer onClose={() => setMasterOpen(false)} />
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
              onClose={() => setDevicesOpen(false)}
              onSessionChanged={() => setSessionRefreshSeq((n) => n + 1)}
              onSignedOut={onSignOut}
            />
          </Suspense>
        </RouteErrorBoundary>
      )}
    </div>
  );
}

