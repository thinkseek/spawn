import { Suspense, useCallback, useMemo, useState } from "react";

import { mergeLiveAgentsIntoSummary } from "../../agent-runtime/snapshot";
import type { DiscoveredTerminal } from "../../agent-runtime/types";
import { fetchGlobalAgents, peekGlobalAgents } from "../../globalAgents";
import { useVisiblePoll } from "../../hooks/useCommon";
import type { PollResult } from "../../storePoll";
import type { Fleet } from "../../fleet";
import { relativeTime } from "../../format";
import { agentNames, nameTask } from "../../home";
import { copyFreshness, nodeAvailability, type Home } from "../../homeModel";
import { sanitizeLinkError } from "../../linkHealth";
import type { FleetContext } from "../../ordering";
import type { SessionRole } from "../../token";
import { RouteErrorBoundary, retryableLazy } from "../RouteErrorBoundary";
import {
  LinkHealthBadge,
  NoticeBanner,
  PageShell,
  useLocale,
  useNow,
} from "../ui";
import { Loading, Skeleton } from "../ui/skeleton";
import {
  AgentsNowCard,
  AttentionEntryBanner,
  ClusterNodesStrip,
  MissionCompletionCard,
  QuickRequestBar,
  StoragePulseStrip,
  SupervisorCard,
  SystemStatusHero,
} from "../home/Home";
import { UpgradeNotices } from "../home/UpgradeNotices";

const loadAgentDetail = () =>
  import("./AgentDetail").then((mod) => ({ default: mod.AgentDetail }));
const AgentDetail = retryableLazy(loadAgentDetail);

export function prefetchAgentDetail(): void {
  void loadAgentDetail().catch(() => {});
}

// The objective-120 HomeView contract is part of the lazy fleet route graph.
export { HomeView } from "../home/HomeView";

interface FleetViewProps {
  home: PollResult<Home>;
  fleet: PollResult<Fleet>;
  context: FleetContext;
  readOnly?: boolean;
  authPending?: boolean;
  role?: SessionRole;
  onShowMissions: () => void;
  onOpenMission?: (missionId: number) => void;
  onOpenTask?: (missionId: number, taskId: number) => void;
  onOpenNewTask?: (missionId: number | null) => void;
  onOpenInbox: (itemKey?: string | null) => void;
  onShowAgents: () => void;
  onOpenMaster?: () => void;
  onShowHardware?: (nodeName?: string) => void;
  selectedId: string | null;
  onSelect: (sessionId: string | null) => void;
  onOpenTimeline: (sessionId: string) => void;
}

function HomeSkeleton({ error }: { error: string | null }) {
  const { t } = useLocale();
  const safeError = sanitizeLinkError(error) ?? (error ? t("同步异常", "sync failed") : null);
  return (
    <div className="mx-auto flex max-w-[1440px] flex-col gap-5 p-4 sm:p-5">
      {safeError && (
        <NoticeBanner role="alert" tone="fail" align="center" className="justify-between">
          <div className="flex flex-wrap items-center justify-between gap-2">
            <span>
              {t(`无法获取控制面状态（${safeError}）`, `Could not read Home (${safeError})`)}
            </span>
            <LinkHealthBadge compact />
          </div>
        </NoticeBanner>
      )}
      <Loading label={t("正在加载系统总览…", "Loading system overview…")} className="flex flex-col gap-4">
        <div className="flex h-10 items-center justify-between gap-3 rounded-card border border-surface-border bg-surface px-3.5 shadow-card">
          <Skeleton width={220} height={18} />
          <Skeleton width={110} height={16} radius={999} />
        </div>
        <div className="flex h-12 items-center gap-2 rounded-card border border-surface-border bg-surface px-3.5 shadow-card">
          <Skeleton width="100%" height={24} radius={8} />
        </div>
        <div className="grid grid-cols-1 items-start gap-4 lg:grid-cols-12">
          <div className="flex flex-col gap-4 lg:col-span-7">
            <Skeleton width="100%" height={340} radius={12} />
          </div>
          <div className="flex flex-col gap-4 lg:col-span-5">
            <Skeleton width="100%" height={148} radius={12} />
            <Skeleton width="100%" height={176} radius={12} />
          </div>
        </div>
        <div className="rounded-card border border-surface-border bg-surface p-4 shadow-card">
          <div className="mb-3 flex items-center justify-between">
            <Skeleton width={120} height={16} />
            <Skeleton width={88} height={20} radius={999} />
          </div>
          <div className="grid grid-cols-1 gap-2.5 sm:grid-cols-2 lg:grid-cols-3 xl:grid-cols-4">
            {[0, 1, 2].map((i) => (
              <Skeleton key={i} width="100%" height={104} radius={10} />
            ))}
          </div>
        </div>
      </Loading>
    </div>
  );
}

export function FleetView(p: FleetViewProps) {
  const {
    home,
    fleet,
    context,
    readOnly = true,
    authPending = false,
    role,
    selectedId,
    onSelect,
    onOpenTimeline,
    onShowMissions,
    onOpenMission,
    onOpenTask,
    onOpenNewTask,
    onOpenInbox,
    onShowAgents,
    onOpenMaster,
    onShowHardware,
  } = p;
  const openHardware =
    onShowHardware ??
    ((nodeName?: string) => {
      if (typeof window !== "undefined") {
        window.location.hash = nodeName
          ? `#/hardware?node=${encodeURIComponent(nodeName)}`
          : "#/hardware";
      }
    });
  const { locale, t } = useLocale();
  const now = useNow(15_000);
  const data = home.data;
  const safeHomeError = sanitizeLinkError(home.error);
  const agents = fleet.data?.agents;
  const selected = agents?.find((agent) => agent.session_id === selectedId) ?? null;
  const names = useMemo(() => agentNames(agents ?? [], context), [agents, context]);
  const [liveTerminals, setLiveTerminals] = useState<DiscoveredTerminal[] | null>(
    () => peekGlobalAgents()?.agents ?? null,
  );
  const pollLiveAgents = !authPending && Boolean(data);
  useVisiblePoll(
    pollLiveAgents,
    15_000,
    async (signal) => {
      const res = await fetchGlobalAgents(false, signal);
      if (res.ok && !signal.aborted) setLiveTerminals(res.data.agents);
    },
    [pollLiveAgents],
  );
  const effectiveRole: SessionRole = useMemo(
    () => role ?? (readOnly ? { kind: "viewer", expiresAtMs: 0 } : { kind: "operator" }),
    [role, readOnly],
  );
  const unifiedAgents = useMemo(
    () => (data ? mergeLiveAgentsIntoSummary(data.agents, liveTerminals, effectiveRole) : null),
    [data, liveTerminals, effectiveRole],
  );
  const freshness =
    data === null
      ? null
      : home.checkedAt == null && home.error === null
        ? { level: "fresh" as const, ageMs: 0 }
        : copyFreshness(data.freshness, home.checkedAt ?? null, now);
  const ageText = data ? relativeTime(home.checkedAt ?? data.generated_at_ms, locale) : "";
  const freshnessLabel = !data
    ? t("连接中", "Connecting")
    : freshness?.level === "fresh"
      ? t(`更新于 ${ageText}`, `Updated ${ageText}`)
      : freshness?.level === "aging"
        ? t(`快照偏旧 · ${ageText}`, `Stale snapshot · ${ageText}`)
        : t(`快照冻结 · ${ageText}`, `Frozen snapshot · ${ageText}`);

  const openAgent = useCallback(
    (session: string) => {
      prefetchAgentDetail();
      onSelect(session);
    },
    [onSelect],
  );

  return (
    <>
      <PageShell
        hideHeader
        title={
          <h1 className="line-clamp-1 break-words text-title font-semibold tracking-tight text-foreground">
            {t("系统总览", "Overview")}
          </h1>
        }
      >
        {!data || authPending ? (
          <HomeSkeleton error={safeHomeError} />
        ) : (
          (() => {
            const allNodesWell = data.cluster.nodes.every(
              (n) => n.state === "live" || (n.state === "lost" && nodeAvailability(n).kind === "intermittent"),
            );
            const urgent =
              data.system_status.tone === "attention" ||
              data.system_status.tone === "degraded" ||
              data.action_required.act_count > 0 ||
              !allNodesWell ||
              Boolean(safeHomeError);
            const hasPendingAction =
              data.action_required.act_count > 0 ||
              data.action_required.items.some((i) => i.tone === "act" && i.attention.kind === "active");
            const quickRequest = !readOnly && (
              <QuickRequestBar
                missions={data.missions.items}
                onOpenDetailed={onOpenNewTask}
                onOpenMission={onOpenMission}
              />
            );
            const statusHero = (
              <SystemStatusHero
                compact={!urgent}
                bannerShown={urgent && hasPendingAction}
                status={data.system_status}
                cluster={data.cluster}
                alwaysOn={data.always_on}
                agents={unifiedAgents ?? data.agents}
                missions={data.missions}
                freshness={data.freshness}
                freshnessLabel={freshnessLabel}
                error={safeHomeError}
                onShowMissions={onShowMissions}
                onShowAgents={onShowAgents}
              />
            );
            const storagePulse = <StoragePulseStrip storage={fleet.data?.health.storage} backups={fleet.data?.health.backups} />;
            const supSessionId =
              data.supervisor.state.kind !== "not_started" ? data.supervisor.state.session_id : null;
            const hasActiveAgentsCard = data.agents.items.some((a) => a.session_id !== supSessionId);
            const workGrid = (
              <div data-testid="home-work-grid" className="grid grid-cols-1 items-stretch gap-4 lg:grid-cols-12">
                <div className={`flex min-w-0 flex-col [&>*]:flex-1 ${hasActiveAgentsCard ? "lg:col-span-5" : "lg:col-span-8"}`}>
                  <MissionCompletionCard
                    model={data.missions}
                    agents={unifiedAgents ?? data.agents}
                    onShowMissions={onShowMissions}
                    onOpenMission={onOpenMission}
                    onOpenTask={onOpenTask}
                    onOpenNewTask={readOnly ? undefined : onOpenNewTask}
                  />
                </div>
                {hasActiveAgentsCard && (
                  <div className="flex min-w-0 flex-col [&>*]:flex-1 lg:col-span-4">
                    <AgentsNowCard
                      model={data.agents}
                      excludeSessionId={supSessionId}
                      onOpenAgent={openAgent}
                      onShowAgents={onShowAgents}
                    />
                  </div>
                )}
                <div className={`flex min-w-0 flex-col [&>*]:flex-1 ${hasActiveAgentsCard ? "lg:col-span-3" : "lg:col-span-4"}`}>
                  <SupervisorCard
                    supervisor={data.supervisor}
                    bannerShown={urgent && hasPendingAction}
                    onOpenAgent={openAgent}
                    onOpenMaster={onOpenMaster}
                  />
                </div>
              </div>
            );
            return (
              <div className="mx-auto flex max-w-[1440px] flex-col gap-3 p-3 pb-[max(1.5rem,env(safe-area-inset-bottom))] sm:gap-4 sm:p-5">
                {freshness?.level === "frozen" && (
                  <NoticeBanner role="status" tone="fail">
                    {t(
                      `快照冻结：控制面状态已 ${Math.floor(freshness.ageMs / 60_000)} 分钟未更新，请先核实节点健康后再派单。`,
                      `Frozen snapshot: the control plane's state is ${Math.floor(freshness.ageMs / 60_000)}m old. Verify node health before dispatching.`,
                    )}
                  </NoticeBanner>
                )}
                <UpgradeNotices home={data} />
                {data.action_required.act_count > 0 && (
                  <AttentionEntryBanner
                    items={data.action_required.items}
                    actCount={data.action_required.act_count}
                    supervisor={data.supervisor}
                    onOpenInbox={onOpenInbox}
                  />
                )}
                {statusHero}
                {!allNodesWell && <ClusterNodesStrip cluster={data.cluster} agents={unifiedAgents ?? data.agents} onShowHardware={openHardware} />}
                {workGrid}
                {allNodesWell ? (
                  <div data-testid="home-infra-layer" className="flex flex-col gap-3 sm:gap-4">
                    <div className="cv-auto-card">
                      <ClusterNodesStrip cluster={data.cluster} agents={unifiedAgents ?? data.agents} onShowHardware={openHardware} />
                    </div>
                    {storagePulse}
                  </div>
                ) : (
                  storagePulse
                )}
                {quickRequest}
              </div>
            );
          })()
        )}
      </PageShell>
      {selected && (
        <RouteErrorBoundary resetKey={selected.session_id} compact>
          <Suspense
            fallback={
              <div
                role="status"
                aria-live="polite"
                className="fixed right-4 bottom-4 z-50 rounded-card border border-surface-border bg-surface px-3 py-2 text-caption text-muted-foreground shadow-card"
              >
                {t("正在加载 Agent 详情…", "Loading agent details…")}
              </div>
            }
          >
            <AgentDetail
              key={selected.session_id}
              agent={selected}
              name={names.get(selected.session_id) ?? null}
              held={nameTask(selected, context)}
              readOnly={readOnly}
              role={role}
              onClose={() => onSelect(null)}
              onOpenTimeline={onOpenTimeline}
            />
          </Suspense>
        </RouteErrorBoundary>
      )}
    </>
  );
}
