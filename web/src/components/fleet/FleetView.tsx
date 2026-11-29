import { Suspense, useCallback, useMemo, useState } from "react";
import { ChevronRight, Inbox, ShieldAlert, X } from "lucide-react";

import { fetchApprovals, readApi, usePoll, type Alert, type PollResult } from "../../api";
import { freshAt } from "../../validated";
import type { Attention } from "../../attention";
import type { Fleet } from "../../fleet";
import { relativeTime } from "../../format";
import { mergeNodeRows, normalizeNodes } from "../../nodes";
import type { NeedItem } from "../../home";
import {
  actionableHomeNeeds,
  agentNames,
  agentsNow,
  buildSystemStatusModel,
  countOutageAlerts,
  digestSince,
  digestWindow,
  missionProgressSummary,
  nameTask,
} from "../../home";
import { tr } from "../../i18n";
import type { Missions } from "../../missions";
import type { FleetContext, Liveness } from "../../ordering";
import {
  effectiveSnapshotFreshness,
  groupAgents,
  missingAlwaysOn,
  residentName,
  uptimeMs,
  usualEngine,
} from "../../ordering";
import {
  DEFAULT_SNOOZE_MS,
  TRIAGE_SNOOZE_KEY,
  TRUST_MODES,
  TRUST_MODE_KEY,
  boundaryMeta,
  buildStatusBrief,
  buildTriageModel,
  classifyApprovalBoundary,
  evaluateAgentCadence,
  type BoundaryKind,
  type TrustMode,
} from "../../triage";
import { useNow } from "../rsi/Phase";
import { RouteErrorBoundary, retryableLazy } from "../RouteErrorBoundary";
import { Badge } from "../aui/kit";
import { useStoredChoice } from "../ViewToggle";
import { FOCUS_RING_INSET, LiveStatus, PageHeader, cx, useLocale } from "../ui";
import { useAway } from "../home/Home";
import { HomeView } from "../home/HomeView";
import { ApprovalsQueue } from "./ApprovalsQueue";
import { MasterComposer } from "./MasterComposer";

const loadAgentDetail = () =>
  import("./AgentDetail").then((mod) => ({ default: mod.AgentDetail }));
const loadFleetDetailsSection = () => import("./FleetDetailsSection");
const loadTriageInboxDrawer = () =>
  import("../home/TriageInboxDrawer").then((mod) => ({ default: mod.TriageInboxDrawer }));

const fetchNodes = (signal: AbortSignal) => readApi("/api/nodes", signal, normalizeNodes);

const AgentDetail = retryableLazy(loadAgentDetail);
const FleetDetailsSection = retryableLazy(loadFleetDetailsSection);
const TriageInboxDrawer = retryableLazy(loadTriageInboxDrawer);

export function prefetchAgentDetail(): void {
  void loadAgentDetail().catch(() => {});
}

export function prefetchFleetDetails(): void {
  void loadFleetDetailsSection().catch(() => {});
}

export function prefetchTriageInbox(): void {
  void loadTriageInboxDrawer().catch(() => {});
}

function readSnoozedMap(nowMs: number): Record<string, number> {
  try {
    const raw = window.localStorage.getItem(TRIAGE_SNOOZE_KEY);
    if (!raw) return {};
    const parsed = JSON.parse(raw) as unknown;
    if (!parsed || typeof parsed !== "object") return {};
    const active: Record<string, number> = {};
    for (const [key, until] of Object.entries(parsed)) {
      if (typeof until === "number" && until > nowMs) active[key] = until;
    }
    return active;
  } catch {
    return {};
  }
}

function writeSnoozedMap(next: Record<string, number>): void {
  try {
    window.localStorage.setItem(TRIAGE_SNOOZE_KEY, JSON.stringify(next));
  } catch {
    // Private mode: snoozes live for the current session only.
  }
}

interface FleetViewProps {
  /** Its agents marked by what is escalated (App, attention.ts). */
  fleet: PollResult<Fleet>;
  /** The dispatcher's view, `/api/attention` (App polls it). */
  attention: PollResult<Attention>;
  /** Residents and held tasks, from /api/missions (App polls it). */
  context: FleetContext;
  /** The missions themselves, for completion progress rows. */
  missions: Missions | null;
  /** The alert window (folded into details digest). */
  alerts: Alert[] | null;
  /** Raw "Needs you" computed in App; filtered to actionable items on Home. */
  needs: NeedItem[];
  /** Action-only filtered needs for Home. */
  actionableNeeds?: NeedItem[];
  onShowMissions: () => void;
  onShowFeatures?: () => void;
  onShowAgents?: () => void;
  selectedId: string | null;
  onSelect: (sessionId: string | null) => void;
  onOpenTimeline: (sessionId: string) => void;
}

/**
 * Primary Overview page (`#fleet`): leads with System Status & Mission Completion,
 * keeps Approvals / Action Required conditional, and folds heavy engineering
 * diagnostics (`AlwaysOnAgents`, `HealthStrip`, `NodeRows`, `FleetBoard`,
 * `Digest`, `Interventions`, `CoreLines`) cleanly at the bottom.
 */
export function FleetView({
  fleet,
  attention,
  context,
  missions,
  alerts,
  needs,
  actionableNeeds,
  selectedId,
  onSelect,
  onOpenTimeline,
  onShowMissions,
  onShowFeatures,
  onShowAgents,
}: FleetViewProps) {
  const { locale } = useLocale();
  const [detailsOpen, setDetailsOpen] = useState(false);
  const [trustMode, setTrustMode] = useStoredChoice<TrustMode>(
    TRUST_MODE_KEY,
    TRUST_MODES,
    "balanced",
  );
  const [inboxOpen, setInboxOpen] = useState(false);
  const [activeBoundary, setActiveBoundary] = useState<BoundaryKind | "all">("all");
  const [snoozedUntilByKey, setSnoozedUntilByKey] = useState<Record<string, number>>(() =>
    readSnoozedMap(Date.now()),
  );
  const [dismissedInterruptSig, setDismissedInterruptSig] = useState<string | null>(null);
  const now = useNow(15_000);
  const approvalsPoll = usePoll("approvals", fetchApprovals, 10_000, {
    live: ["approvals"],
  });
  const nodesPoll = usePoll("nodes", fetchNodes, 30_000, {
    live: ["nodes"],
  });
  const data = fleet.data;
  const effectiveNodes = useMemo(
    () => mergeNodeRows(nodesPoll.data, data?.nodes),
    [nodesPoll.data, data?.nodes],
  );
  const selected =
    data?.agents.find((agent) => agent.session_id === selectedId) ?? null;
  const updated = data?.health.generated_at_ms ?? null;
  const agents = data?.agents;
  const groups = useMemo(() => groupAgents(agents ?? [], context), [agents, context]);
  const names = useMemo(() => agentNames(agents ?? [], context), [agents, context]);
  const onBoard = agents?.find((agent) => agent.role === "supervisor") ?? null;
  const supervisor = useMemo(
    () => ({
      session:
        attention.data?.supervisor?.session_id ?? onBoard?.session_id ?? "session_supervisor",
      live: attention.data?.supervisor?.live ?? onBoard?.live ?? true,
    }),
    [
      attention.data?.supervisor?.session_id,
      attention.data?.supervisor?.live,
      onBoard?.session_id,
      onBoard?.live,
    ],
  );
  const engine = useMemo(() => usualEngine(agents ?? []), [agents]);
  const alwaysOn = groups[0].agents;
  const missing = useMemo(() => missingAlwaysOn(agents ?? [], context), [agents, context]);
  const liveness = useMemo<Liveness>(
    () => ({
      total: alwaysOn.length + missing.length,
      up: alwaysOn.filter((agent) => agent.live).length,
      shortest: alwaysOn.reduce<Liveness["shortest"]>((best, agent) => {
        const ms = uptimeMs(agent);
        if (ms === null || agent.started_at_ms === null || (best && best.ms <= ms)) return best;
        const name =
          agent.role === "supervisor"
            ? "supervisor"
            : `resident ${residentName(agent, context) ?? agent.agent_id}`;
        return { name, ms, since: agent.started_at_ms };
      }, null),
    }),
    [alwaysOn, missing.length, context],
  );

  const latestNodeBeatMs = useMemo(() => {
    if (!effectiveNodes.length) return null;
    let max: number | null = null;
    for (const node of effectiveNodes) {
      if (node.sampled_ms !== null && (max === null || node.sampled_ms > max)) {
        max = node.sampled_ms;
      }
    }
    return max;
  }, [effectiveNodes]);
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
  );
  const freshnessLabel = data
    ? freshness.level === "fresh"
      ? displayUpdated
        ? tr(locale, `更新于 ${relativeTime(displayUpdated)}`, `Updated ${relativeTime(displayUpdated)}`)
        : tr(locale, "实时", "Live")
      : `${freshness.label} · ${displayUpdated ? relativeTime(displayUpdated) : "live"}`
    : tr(locale, "连接中", "Connecting");

  const away = useAway();
  const openAgent = useCallback(
    (session: string) => {
      prefetchAgentDetail();
      onSelect(session);
    },
    [onSelect],
  );
  const openInbox = useCallback(
    (boundary?: BoundaryKind) => {
      prefetchTriageInbox();
      onSelect(null);
      setActiveBoundary(boundary ?? "all");
      setInboxOpen(true);
    },
    [onSelect],
  );
  const snoozeEntry = useCallback((entryId: string) => {
    const until = Date.now() + DEFAULT_SNOOZE_MS;
    setSnoozedUntilByKey((prev) => {
      const next = { ...prev, [entryId]: until };
      writeSnoozedMap(next);
      return next;
    });
  }, []);
  const clearSnoozed = useCallback(() => {
    setSnoozedUntilByKey({});
    writeSnoozedMap({});
  }, []);

  const agentsNowModel = useMemo(
    () => agentsNow(agents ?? null, context),
    [agents, context],
  );

  const actionItems = useMemo(
    () => actionableNeeds ?? actionableHomeNeeds(needs),
    [actionableNeeds, needs],
  );
  const missionProgress = useMemo(
    () => missionProgressSummary(missions, now),
    [missions, now],
  );
  const digest = useMemo(() => {
    const span = digestWindow(now, away?.from ?? null);
    return digestSince(missions, alerts, now, span.since, agents ?? null, span.away);
  }, [away?.from, missions, alerts, now, agents]);
  const triage = useMemo(
    () =>
      buildTriageModel({
        needs: actionItems,
        allNeeds: needs,
        approvals: approvalsPoll.data?.items ?? [],
        freshnessLevel: freshness.level,
        snoozedUntilByKey,
        nowMs: now,
        locale,
      }),
    [actionItems, needs, approvalsPoll.data?.items, freshness.level, snoozedUntilByKey, now, locale],
  );
  const agentCadenceById = useMemo(() => {
    const map = new Map<string, ReturnType<typeof evaluateAgentCadence>>();
    for (const agent of agents ?? []) {
      map.set(agent.session_id, evaluateAgentCadence(agent, now, locale));
    }
    return map;
  }, [agents, now, locale]);
  const systemStatus = useMemo(
    () =>
      buildSystemStatusModel({
        health: data?.health ?? null,
        liveness,
        agents: agents ?? null,
        nodes: effectiveNodes,
        missionProgress,
        actionCount: actionItems.filter((item) => item.tone === "act").length,
        criticalOutageCount: countOutageAlerts(actionItems),
        freshnessLevel: freshness.level,
      }),
    [data?.health, effectiveNodes, liveness, agents, missionProgress, actionItems, freshness.level],
  );
  const briefText = useMemo(
    () =>
      buildStatusBrief({
        status: systemStatus,
        progress: missionProgress,
        triage,
        digest,
        locale,
      }),
    [systemStatus, missionProgress, triage, digest, locale],
  );

  const interruptSig = triage.interruptItems.map((item) => item.id).join("|");
  const topInterrupt = triage.interruptItems[0] ?? null;
  const showInterruptStrip = Boolean(topInterrupt && interruptSig !== dismissedInterruptSig);

  const interruptBanner = showInterruptStrip && topInterrupt ? (
    <div
      role="status"
      className="flex min-w-0 items-center gap-2 rounded-control border border-destructive/25 bg-fail-tint px-3 py-2 text-caption text-destructive"
    >
      <ShieldAlert size={14} className="shrink-0" aria-hidden="true" />
      <Badge tone="danger">{boundaryMeta(topInterrupt.boundary, locale).label}</Badge>
      <span className="min-w-0 flex-1 truncate font-medium text-foreground">
        {topInterrupt.title}
      </span>
      {triage.interruptCount > 1 && (
        <span className="tnum shrink-0 text-micro font-medium text-destructive">
          {tr(locale, `共 ${triage.interruptCount} 项拦截`, `${triage.interruptCount} blockers`)}
        </span>
      )}
      <button
        type="button"
        onClick={() => openInbox(topInterrupt.boundary)}
        className={cx(
          "shrink-0 rounded-chip bg-surface px-2.5 py-0.5 text-micro font-semibold text-foreground shadow-hairline hover:bg-surface-hover",
          FOCUS_RING_INSET,
        )}
      >
        {tr(locale, "立即裁决", "Review")}
      </button>
      <button
        type="button"
        onClick={() => setDismissedInterruptSig(interruptSig)}
        aria-label={tr(locale, "暂收顶部硬阻断提醒", "Dismiss interrupt strip")}
        className={cx(
          "shrink-0 rounded-chip p-1 text-muted-foreground hover:bg-surface/60 hover:text-foreground",
          FOCUS_RING_INSET,
        )}
      >
        <X size={13} aria-hidden="true" />
      </button>
    </div>
  ) : undefined;

  return (
    <main className="flex min-h-0 min-w-0 flex-1 flex-col bg-page-canvas">
      <PageHeader
        title={
          <h1 className="truncate text-body font-semibold text-foreground">
            {tr(locale, "系统总览", "Overview")}
          </h1>
        }
      >
        <button
          type="button"
          onClick={() => openInbox()}
          onMouseEnter={prefetchTriageInbox}
          onFocus={prefetchTriageInbox}
          className={cx(
            "inline-flex items-center gap-1.5 rounded-chip px-2.5 py-1 text-caption font-medium transition-colors",
            triage.interruptCount > 0
              ? "bg-fail-tint text-destructive hover:opacity-90"
              : triage.totalCount > 0
                ? "bg-wait-tint text-warning hover:opacity-90"
                : "border border-surface-border/80 bg-surface text-muted-foreground hover:bg-surface-hover hover:text-foreground",
            FOCUS_RING_INSET,
          )}
        >
          <Inbox size={13} aria-hidden="true" />
          <span>{tr(locale, "通知箱", "Inbox")}</span>
          <span className="tnum font-semibold">{triage.totalCount}</span>
        </button>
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
            <HomeView
              now={now}
              systemStatus={systemStatus}
              missionProgress={missionProgress}
              freshnessLevel={freshness.level}
              freshnessLabel={freshnessLabel}
              actionableNeeds={actionItems}
              interruptBanner={interruptBanner}
              trustMode={trustMode}
              onTrustModeChange={setTrustMode}
              digest={digest}
              awayAtMs={away?.at ?? null}
              briefText={briefText}
              triageSummary={{
                totalCount: triage.totalCount,
                interruptCount: triage.interruptCount,
                absorbedCount: triage.absorbedCount + triage.coalescedCount,
              }}
              onOpenInbox={openInbox}
              agentCadenceById={agentCadenceById}
              masterControl={<MasterComposer />}
              agents={agentsNowModel}
              onOpenAgent={openAgent}
              onShowNodes={() => setDetailsOpen(true)}
              onShowMissions={onShowMissions}
              onShowAgents={onShowAgents ?? (() => undefined)}
              onShowFeatures={onShowFeatures ?? (() => undefined)}
            />

            <button
              type="button"
              onClick={() => setDetailsOpen((value) => !value)}
              onMouseEnter={prefetchFleetDetails}
              onFocus={prefetchFleetDetails}
              aria-expanded={detailsOpen}
              className={cx(
                "mt-1 flex items-center gap-1.5 self-start rounded-control px-2 py-1 text-caption font-medium text-muted-foreground hover:bg-surface-hover hover:text-foreground",
                FOCUS_RING_INSET,
              )}
            >
              <ChevronRight
                size={12}
                aria-hidden="true"
                className={cx("transition-transform motion-reduce:transition-none", detailsOpen && "rotate-90")}
              />
              {tr(locale, "展开系统详情与工程指标", "System details & engineering metrics")}
              <span className="tnum font-normal text-faint-foreground">
                {tr(
                  locale,
                  `${data.agents.length} 个 Agent · 节点 · 资源 · 主控日志`,
                  `${data.agents.length} agents · nodes · resources · digest`,
                )}
              </span>
            </button>

            {detailsOpen && (
              <RouteErrorBoundary resetKey="fleet-details" compact>
                <Suspense
                  fallback={
                    <div
                      role="status"
                      className="rounded-card border border-surface-border bg-surface px-4 py-3 text-caption text-muted-foreground"
                    >
                      {tr(locale, "正在加载系统详情与工程指标…", "Loading system details & engineering metrics…")}
                    </div>
                  }
                >
                  <FleetDetailsSection
                    now={now}
                    data={data}
                    attention={attention}
                    context={context}
                    missions={missions}
                    alerts={alerts}
                    agents={agents}
                    awayFromMs={away?.from ?? null}
                    awayAtMs={away?.at ?? null}
                    supervisor={supervisor}
                    alwaysOn={alwaysOn}
                    missing={missing}
                    liveness={liveness}
                    groups={groups}
                    engine={engine}
                    nodesPoll={nodesPoll}
                    selectedId={selectedId}
                    onSelect={onSelect}
                  />
                </Suspense>
              </RouteErrorBoundary>
            )}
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

      {inboxOpen && (
        <RouteErrorBoundary resetKey="triage-inbox" compact>
          <Suspense
            fallback={
              <div
                role="status"
                aria-live="polite"
                className="fixed bottom-4 right-4 z-50 rounded-card border border-surface-border bg-surface px-3 py-2 text-caption text-muted-foreground shadow-card"
              >
                {tr(locale, "正在加载分诊通知箱…", "Loading triage inbox…")}
              </div>
            }
          >
            <TriageInboxDrawer
              triage={triage}
              activeBoundary={activeBoundary}
              onSelectBoundary={setActiveBoundary}
              approvalsPanel={
                <ApprovalsQueue
                  variant="embedded"
                  externalApprovals={approvalsPoll}
                  onOpenAgent={(sessionId) => {
                    setInboxOpen(false);
                    openAgent(sessionId);
                  }}
                  filterItem={(item) => {
                    const id = `approval:${item.id}`;
                    const cls = classifyApprovalBoundary(item);
                    if (cls.boundary !== "risk" && (snoozedUntilByKey[id] ?? 0) > now) {
                      return false;
                    }
                    return activeBoundary === "all" || cls.boundary === activeBoundary;
                  }}
                  itemBadge={(item) => {
                    const cls = classifyApprovalBoundary(item);
                    const meta = boundaryMeta(cls.boundary, locale);
                    return <Badge tone={meta.tone}>{meta.label}</Badge>;
                  }}
                />
              }
              onOpenAgent={openAgent}
              onSnooze={snoozeEntry}
              onClearSnoozed={clearSnoozed}
              onClose={() => setInboxOpen(false)}
            />
          </Suspense>
        </RouteErrorBoundary>
      )}
    </main>
  );
}
