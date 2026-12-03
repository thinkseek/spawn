import { Suspense, useCallback, useMemo } from "react";

import type { PollResult } from "../../storePoll";
import type { Fleet } from "../../fleet";
import { relativeTime } from "../../format";
import { agentNames, nameTask } from "../../home";
import type { Home } from "../../homeModel";
import { copyFreshness } from "../../homeModel";
import { tr } from "../../i18n";
import type { FleetContext } from "../../ordering";
import { RouteErrorBoundary, retryableLazy } from "../RouteErrorBoundary";
import { LiveStatus, PageHeader, useLocale, useNow } from "../ui";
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
  onShowMissions: () => void;
  onShowAgents: () => void;
  onOpenMaster: () => void;
  selectedId: string | null;
  onSelect: (sessionId: string | null) => void;
  onOpenTimeline: (sessionId: string) => void;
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
  selectedId,
  onSelect,
  onOpenTimeline,
  onShowMissions,
  onShowAgents,
  onOpenMaster,
}: FleetViewProps) {
  const { locale } = useLocale();
  const now = useNow(15_000);
  const data = home.data;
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
        <LiveStatus error={home.error} freshness={freshness?.level ?? "fresh"} label={freshnessLabel} />
      </PageHeader>

      {!data ? (
        <div className="grid flex-1 place-items-center">
          <p className="text-caption text-faint-foreground">
            {home.error
              ? tr(locale, `无法获取控制面状态：${home.error}`, `Could not read Home: ${home.error}`)
              : tr(locale, "正在加载系统状态与任务进度…", "Loading system status and missions…")}
          </p>
        </div>
      ) : (
        <div className="min-h-0 flex-1 overflow-y-auto">
          <div className="mx-auto flex max-w-[1200px] flex-col gap-3 p-3 sm:p-4">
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
              error={home.error}
              onOpenAgent={openAgent}
              onOpenMaster={onOpenMaster}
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
