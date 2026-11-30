import { Suspense, useCallback, useMemo } from "react";

import type { PollResult } from "../../api";
import type { Approvals } from "../../approvals";
import { freshAt } from "../../validated";
import type { Attention } from "../../attention";
import type { Fleet } from "../../fleet";
import { relativeTime } from "../../format";
import type { NeedItem, SystemLivenessInput } from "../../home";
import {
  agentNames,
  agentsNow,
  allNotes,
  buildSystemStatusModel,
  countOutageAlerts,
  latestNotes,
  missionProgressSummary,
  nameTask,
} from "../../home";
import { tr } from "../../i18n";
import type { Missions } from "../../missions";
import type { FleetContext } from "../../ordering";
import { effectiveSnapshotFreshness, groupAgents, missingAlwaysOn } from "../../ordering";
import { reachable } from "../../agentStatus";
import { RouteErrorBoundary, retryableLazy } from "../RouteErrorBoundary";
import { LiveStatus, PageHeader, useLocale, useNow } from "../ui";
import { HomeView } from "../home/HomeView";
import { ActionRequired } from "../home/ActionRequired";
import { SupervisorNotes } from "../home/Home";

const loadAgentDetail = () =>
  import("./AgentDetail").then((mod) => ({ default: mod.AgentDetail }));

const AgentDetail = retryableLazy(loadAgentDetail);

export function prefetchAgentDetail(): void {
  void loadAgentDetail().catch(() => {});
}

interface FleetViewProps {
  /** Its agents marked by what is escalated (App, attention.ts). */
  fleet: PollResult<Fleet>;
  /** The dispatcher's view, `/api/attention` (App polls it): the supervisor's lines. */
  attention: PollResult<Attention>;
  /** Residents and held tasks, from /api/missions (App polls it). */
  context: FleetContext;
  /** The missions themselves, for completion progress rows. */
  missions: Missions | null;
  /** App's actionable "Needs you" items: the same list the sidebar badge counts. */
  actionableNeeds: NeedItem[];
  /** `/api/approvals` (App polls it): folded into Action Required. */
  approvals: PollResult<Approvals>;
  onShowMissions: () => void;
  onShowAgents: () => void;
  selectedId: string | null;
  onSelect: (sessionId: string | null) => void;
  onOpenTimeline: (sessionId: string) => void;
}

/**
 * Overview (`#fleet`): system status, the one "Action Required" card, the
 * supervisor's fresh lines, mission progress and who works now. Engineering
 * detail lives on its own pages (Hardware, Agents, Scorecard).
 */
export function FleetView({
  fleet,
  attention,
  context,
  missions,
  actionableNeeds,
  approvals,
  selectedId,
  onSelect,
  onOpenTimeline,
  onShowMissions,
  onShowAgents,
}: FleetViewProps) {
  const { locale } = useLocale();
  const now = useNow(15_000);
  const data = fleet.data;
  const selected =
    data?.agents.find((agent) => agent.session_id === selectedId) ?? null;
  const updated = data?.health.generated_at_ms ?? null;
  const agents = data?.agents;
  const names = useMemo(() => agentNames(agents ?? [], context), [agents, context]);
  const liveness = useMemo<SystemLivenessInput>(() => {
    const alwaysOn = groupAgents(agents ?? [], context)[0].agents;
    return {
      total: alwaysOn.length + missingAlwaysOn(agents ?? [], context).length,
      up: alwaysOn.filter((agent) => reachable(agent.status)).length,
    };
  }, [agents, context]);

  const latestNodeBeatMs = useMemo(() => {
    if (!data?.nodes.length) return null;
    let max: number | null = null;
    for (const node of data.nodes) {
      if (node.sampled_ms !== null && (max === null || node.sampled_ms > max)) {
        max = node.sampled_ms;
      }
    }
    return max;
  }, [data?.nodes]);
  const rawSnapshotAt = data?.generated_at_ms ?? updated;
  const snapshotAt = rawSnapshotAt !== null ? freshAt(rawSnapshotAt, fleet.checkedAt) : null;
  const displayUpdated = updated !== null ? freshAt(updated, fleet.checkedAt) : null;
  const freshness = effectiveSnapshotFreshness(
    rawSnapshotAt,
    snapshotAt,
    now,
    fleet.checkedAt,
    fleet.error,
    latestNodeBeatMs,
    locale,
  );
  const freshnessLabel = data
    ? freshness.level === "fresh"
      ? displayUpdated
        ? tr(locale, `更新于 ${relativeTime(displayUpdated, locale)}`, `Updated ${relativeTime(displayUpdated, locale)}`)
        : tr(locale, "实时", "Live")
      : `${freshness.label} · ${displayUpdated ? relativeTime(displayUpdated, locale) : tr(locale, "实时", "live")}`
    : tr(locale, "连接中", "Connecting");

  const openAgent = useCallback(
    (session: string) => {
      prefetchAgentDetail();
      onSelect(session);
    },
    [onSelect],
  );
  const agentsNowModel = useMemo(
    () => agentsNow(agents ?? null, context, locale),
    [agents, context, locale],
  );
  const missionProgress = useMemo(
    () => missionProgressSummary(missions, now),
    [missions, now],
  );
  const notes = useMemo(() => latestNotes(attention.data, now), [attention.data, now]);
  const noteRows = useMemo(() => allNotes(attention.data), [attention.data]);
  const systemStatus = useMemo(
    () =>
      buildSystemStatusModel({
        health: data?.health ?? null,
        liveness,
        agents: agents ?? null,
        nodes: data?.nodes ?? [],
        missionProgress,
        actionCount: actionableNeeds.filter((item) => item.tone === "act").length,
        criticalOutageCount: countOutageAlerts(actionableNeeds),
        freshnessLevel: freshness.level,
      }),
    [data?.health, data?.nodes, liveness, agents, missionProgress, actionableNeeds, freshness.level],
  );

  return (
    <main className="flex min-h-0 min-w-0 flex-1 flex-col bg-page-canvas">
      <PageHeader
        repeatsNav
        title={
          <h1 className="truncate text-body font-semibold text-foreground">
            {tr(locale, "系统总览", "Overview")}
          </h1>
        }
      >
        <LiveStatus
          error={fleet.error}
          freshness={freshness.level}
          label={freshnessLabel}
        />
      </PageHeader>

      {!data ? (
        <div className="grid flex-1 place-items-center">
          <p className="text-caption text-faint-foreground">
            {fleet.error
              ? tr(locale, `无法获取控制面状态：${fleet.error}`, `Could not reach the fleet API: ${fleet.error}`)
              : tr(locale, "正在加载系统状态与任务进度…", "Loading system status and missions…")}
          </p>
        </div>
      ) : (
        <div className="min-h-0 flex-1 overflow-y-auto">
          <div className="mx-auto flex max-w-[1200px] flex-col gap-3 p-3 sm:p-4">
            {freshness.level === "frozen" && (
              <div
                role="status"
                className="rounded-lg border border-destructive/30 bg-fail-tint px-3 py-2 text-caption text-destructive"
              >
                {freshness.label}
                {tr(locale, "：控制面快照未及时更新", ": the control-plane snapshot has stalled")}
                {freshness.driftMs !== null && freshness.driftMs > 0
                  ? tr(
                      locale,
                      `（节点心跳仍领先 ${Math.floor(freshness.driftMs / 60_000)}m）`,
                      ` (node heartbeats lead by ${Math.floor(freshness.driftMs / 60_000)}m)`,
                    )
                  : freshness.ageMs !== null
                    ? tr(
                        locale,
                        `（已滞后 ${Math.floor(freshness.ageMs / 60_000)}m）`,
                        ` (${Math.floor(freshness.ageMs / 60_000)}m behind)`,
                      )
                    : ""}
                {tr(locale, "，请先核实节点健康后再派单。", ". Verify node health before dispatching.")}
              </div>
            )}

            <HomeView
              systemStatus={systemStatus}
              missionProgress={missionProgress}
              actionRequired={
                <ActionRequired needs={actionableNeeds} approvals={approvals} onOpenAgent={openAgent} />
              }
              notes={<SupervisorNotes model={notes} all={noteRows} />}
              agents={agentsNowModel}
              onOpenAgent={openAgent}
              onShowMissions={onShowMissions}
              onShowAgents={onShowAgents}
            />
          </div>
        </div>
      )}

      {selected && (
        <RouteErrorBoundary resetKey={selected.session_id} compact>
          <Suspense
            fallback={
              <div
                role="status"
                aria-live="polite"
                className="fixed bottom-4 right-4 z-50 rounded-card border border-surface-border bg-surface px-3 py-2 text-caption text-muted-foreground shadow-card"
              >
                {tr(locale, "正在加载 Agent 详情…", "Loading agent details…")}
              </div>
            }
          >
            <AgentDetail
              key={selected.session_id}
              agent={selected}
              name={names.get(selected.session_id) ?? null}
              held={nameTask(selected, context)}
              onClose={() => onSelect(null)}
              onOpenTimeline={onOpenTimeline}
            />
          </Suspense>
        </RouteErrorBoundary>
      )}
    </main>
  );
}
