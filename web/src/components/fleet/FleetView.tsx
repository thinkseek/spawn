import { Suspense, useCallback, useMemo } from "react";

import type { PollResult } from "../../storePoll";
import type { Fleet } from "../../fleet";
import { relativeTime } from "../../format";
import { agentNames, nameTask } from "../../home";
import type { Home } from "../../homeModel";
import { copyFreshness } from "../../homeModel";
import { tr } from "../../i18n";
import { sanitizeLinkError } from "../../linkHealth";
import type { FleetContext } from "../../ordering";
import { RouteErrorBoundary, retryableLazy } from "../RouteErrorBoundary";
import { LinkHealthBadge, LiveStatus, PageHeader, useLocale, useNow } from "../ui";
import { Loading, Skeleton } from "../ui/skeleton";
import { HomeView } from "../home/HomeView";

const loadAgentDetail = () =>
  import("./AgentDetail").then((mod) => ({ default: mod.AgentDetail }));

const AgentDetail = retryableLazy(loadAgentDetail);

export function prefetchAgentDetail(): void {
  void loadAgentDetail().catch(() => {});
}

interface FleetViewProps {
  /** `GET /api/home` (App polls it): everything Home shows. */
  home: PollResult<Home>;
  /** The fleet board, for the agent drawer alone (App polls it). */
  fleet: PollResult<Fleet>;
  /** Residents and held tasks, from /api/missions: the drawer's names. */
  context: FleetContext;
  readOnly?: boolean;
  onShowMissions: () => void;
  onOpenMission?: (missionId: number) => void;
  onShowAgents: () => void;
  onOpenMaster?: () => void;
  onShowHardware?: (nodeName?: string) => void;
  selectedId: string | null;
  onSelect: (sessionId: string | null) => void;
  onOpenTimeline: (sessionId: string) => void;
}

function HomeSkeleton({
  error,
  locale,
}: {
  error: string | null;
  locale: "zh" | "en";
}) {
  const safeError = sanitizeLinkError(error) ?? (error ? tr(locale, "同步异常", "sync failed") : null);
  return (
    <div className="min-h-0 flex-1 overflow-y-auto">
      <div className="mx-auto flex max-w-[1360px] flex-col gap-5 p-4 sm:p-6">
        {safeError && (
          <div
            role="alert"
            className="flex flex-wrap items-center justify-between gap-2 rounded-card border border-destructive/30 bg-fail-tint px-3.5 py-2.5 text-caption text-destructive"
          >
            <span>{tr(locale, `无法获取控制面状态（${safeError}）`, `Could not read Home (${safeError})`)}</span>
            <LinkHealthBadge compact />
          </div>
        )}
        <Loading
          label={tr(locale, "正在加载系统总览…", "Loading system overview…")}
          className="flex flex-col gap-5"
        >
          <div className="rounded-card border border-surface-border bg-surface p-4 shadow-card sm:p-5">
            <div className="flex items-center justify-between gap-3 border-b border-surface-border pb-3">
              <Skeleton width={180} height={18} />
              <Skeleton width={130} height={20} radius={999} />
            </div>
            <Skeleton width="100%" height={28} className="mt-3" />
            <div className="mt-5 grid grid-cols-2 gap-3 lg:grid-cols-4">
              {Array.from({ length: 4 }).map((_, idx) => (
                <Skeleton key={idx} width="100%" height={76} radius={10} />
              ))}
            </div>
          </div>
          <div className="rounded-card border border-surface-border bg-surface p-4 shadow-card">
            <div className="mb-3 flex items-center justify-between">
              <Skeleton width={120} height={16} />
              <Skeleton width={88} height={20} radius={999} />
            </div>
            <div className="grid grid-cols-1 gap-2.5 sm:grid-cols-2 lg:grid-cols-3 xl:grid-cols-4">
              {Array.from({ length: 3 }).map((_, idx) => (
                <Skeleton key={idx} width="100%" height={104} radius={10} />
              ))}
            </div>
          </div>
          <div className="grid grid-cols-1 items-start gap-3 lg:grid-cols-12">
            <div className="flex flex-col gap-3 lg:col-span-7">
              <Skeleton width="100%" height={132} radius={12} />
              <Skeleton width="100%" height={220} radius={12} />
            </div>
            <div className="flex flex-col gap-3 lg:col-span-5">
              <Skeleton width="100%" height={180} radius={12} />
              <Skeleton width="100%" height={180} radius={12} />
            </div>
          </div>
        </Loading>
      </div>
    </div>
  );
}

/**
 * Overview (`#fleet`): Home's one read model, drawn (`GET /api/home`):
 * system status and its reasons, the one "Action Required" card, the
 * supervisor, mission progress and who works now. Engineering detail lives
 * on its own pages (Hardware, Agents, Scorecard).
 */
export function FleetView({
  home,
  fleet,
  context,
  readOnly = false,
  selectedId,
  onSelect,
  onOpenTimeline,
  onShowMissions,
  onOpenMission,
  onShowAgents,
  onOpenMaster,
  onShowHardware,
}: FleetViewProps) {
  const { locale } = useLocale();
  const now = useNow(15_000);
  const data = home.data;
  const safeHomeError = sanitizeLinkError(home.error);
  const agents = fleet.data?.agents;
  const selected = agents?.find((agent) => agent.session_id === selectedId) ?? null;
  const names = useMemo(() => agentNames(agents ?? [], context), [agents, context]);
  // How old this page's copy is, by the server's thresholds; a copy shown
  // from the last visit before its first read counts as fresh.
  const freshness =
    data === null
      ? null
      : home.checkedAt == null && home.error === null
        ? { level: "fresh" as const, ageMs: 0 }
        : copyFreshness(data.freshness, home.checkedAt ?? null, now);
  const freshnessLabel = data
    ? freshness?.level === "fresh"
      ? tr(locale, `更新于 ${relativeTime(home.checkedAt ?? data.generated_at_ms, locale)}`, `Updated ${relativeTime(home.checkedAt ?? data.generated_at_ms, locale)}`)
      : freshness?.level === "aging"
        ? tr(locale, `快照偏旧 · ${relativeTime(home.checkedAt ?? data.generated_at_ms, locale)}`, `Stale snapshot · ${relativeTime(home.checkedAt ?? data.generated_at_ms, locale)}`)
        : tr(locale, `快照冻结 · ${relativeTime(home.checkedAt ?? data.generated_at_ms, locale)}`, `Frozen snapshot · ${relativeTime(home.checkedAt ?? data.generated_at_ms, locale)}`)
    : tr(locale, "连接中", "Connecting");

  const openAgent = useCallback(
    (session: string) => {
      prefetchAgentDetail();
      onSelect(session);
    },
    [onSelect],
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
        <LinkHealthBadge compact />
        <LiveStatus error={safeHomeError} freshness={freshness?.level ?? "fresh"} label={freshnessLabel} />
      </PageHeader>

      {!data ? (
        <HomeSkeleton error={safeHomeError} locale={locale} />
      ) : (
        <div className="min-h-0 flex-1 overflow-y-auto">
          <div className="mx-auto flex max-w-[1360px] flex-col gap-5 p-4 sm:p-6">
            {freshness?.level === "frozen" && (
              <div
                role="status"
                className="rounded-lg border border-destructive/30 bg-fail-tint px-3 py-2 text-caption text-destructive"
              >
                {tr(
                  locale,
                  `快照冻结：控制面状态已 ${Math.floor(freshness.ageMs / 60_000)} 分钟未更新，请先核实节点健康后再派单。`,
                  `Frozen snapshot: the control plane's state is ${Math.floor(freshness.ageMs / 60_000)}m old. Verify node health before dispatching.`,
                )}
              </div>
            )}

            <HomeView
              home={data}
              error={safeHomeError}
              readOnly={readOnly}
              onOpenAgent={openAgent}
              onOpenMaster={onOpenMaster}
              onShowMissions={onShowMissions}
              onOpenMission={onOpenMission}
              onShowAgents={onShowAgents}
              onShowHardware={onShowHardware}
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
