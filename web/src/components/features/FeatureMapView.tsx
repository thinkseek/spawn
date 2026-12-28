import {
  ArrowUpRight,
  Crosshair,
  FileSearch,
  GitBranch,
  LayoutGrid,
  ListTree,
  Network,
  OctagonAlert,
  RefreshCw,
  ShieldAlert,
  ShieldCheck,
  UserRoundX,
  X,
} from "lucide-react";
import { Suspense, useCallback, useEffect, useMemo, useRef, useState } from "react";

import { RouteErrorBoundary, retryableLazy } from "../RouteErrorBoundary";

import { buildFeatureLookup, normalizeScorecardAbScopes, rollupAbByFeature, type FeatureAbRollup } from "../../abExperiments";
import { peekApi, readApi } from "../../api";
import { useStorePoll } from "../../storePoll";
import { relativeTime } from "../../format";
import { freshAt } from "../../validated";
import type {
  Feature,
  FeatureMission,
  FeatureTruthKind,
  IntentFilter,
  SingleTruthCounts,
} from "../../features";
import {
  TRUTH_BAR_TONE,
  baselineTtlLabel,
  deriveMissionStatusSummary,
  evidenceGapLabel,
  evidenceGapNextStep,
  humanizeTruthReason,
  type MissionStatusVerdictKind,
} from "../../featureStatusVisual";
import {
  CHAIN_TIER_LABEL,
  FEATURE_TRUTH_KINDS,
  PRIORITY_BAND_STYLE,
  TRUTH_INFO,
  backlogExplanation,
  blockerText,
  countSingleTruth,
  featureSummary,
  featureTitle,
  featureTruthBlurb,
  featureTruthLabel,
  featuresForIntent,
  gapText,
  groupByTruth,
  missionText,
  objectiveName,
  ownerText,
} from "../../features";
import { truthVerdict, type FeatureTruthResponse } from "../../featureCoverage";
import {
  EMPTY_KEYED_TRUTH,
  fetchFeatureMap,
  keyedTruthForMission,
  peekFeatureMap,
  peekFeatureTruth,
  loadMissionTruth,
  visibleTruthRead,
  type KeyedTruthRead,
  type TruthRead,
} from "../../featuresApi";
import {
  CLIENT_BUILD_HEAD,
  buildUpdateDecision,
  requestServiceWorkerUpdate,
} from "../../buildHead";
import type {
  FeatureMindMapTree,
  FileIndex,
  GraphGroupingMode,
  GraphValidationIssue,
  MindMapTreeNode,
  RelationIndex,
} from "../../featuresGraph";
import {
  buildActiveSpineModel,
  buildFeatureMindMapTree,
  buildFileIndex,
  buildRelationIndex,
  mindMapEscapeAction,
  validateFeatureGraph,
} from "../../featuresGraph";
import { Card, Drawer, FOCUS_RING, LiveStatus, PageHeader, TONE_CHIP, chip, cx, tr, useLocale } from "../ui";
import { ActiveSpineView } from "./ActiveSpineView";
import { FeatureInspector } from "./FeatureInspector";
import { FeatureMindMap } from "./FeatureMindMap";
import { RootIntentBar } from "./RootIntentBar";

// Coverage reads its own APIs and is the less visited tab: its own chunk.
const CoveragePage = retryableLazy(() =>
  import("./CoveragePage").then((module) => ({ default: module.CoveragePage })),
);

export type ViewMode = "spine" | "mindmap" | "columns";

/** Read the map ahead of a click (routePrefetch.ts); the truth enrichment
 * waits for the view, which knows its mission. */
export async function warmFeatureMap(): Promise<void> {
  await fetchFeatureMap(new AbortController().signal);
}

interface FeatureMapViewProps {
  /** Open a task's session timeline: the evidence behind a capability. */
  onOpenSession: (sessionId: string) => void;
  /** The Coverage tab is open (`#/features/coverage`), instead of the map. */
  coverage: boolean;
  onCoverageChange: (open: boolean) => void;
  /** Optional active project id carried from Projects (`#/features?mission=<id>`). */
  initialMissionId?: number | null;
  readOnly?: boolean;
}

/** The Feature map: a mission's capabilities, planned, implemented,
 * verified and live, each with the records that say so. Three views of one
 * map (dependencies, mind map, state columns); a click on any capability
 * opens its inspector. States remain strictly server-derived from Spawn's
 * event log. */
export function FeatureMapView({
  onOpenSession,
  coverage,
  onCoverageChange,
  initialMissionId = null,
  readOnly = true,
}: FeatureMapViewProps) {
  const { locale } = useLocale();
  // The map paints at once from the page's last read, then reads again; a
  // landing or task change (the stream's "missions") reads it sooner.
  const poll = useStorePoll("features", fetchFeatureMap, 15_000, {
    checked: true,
    live: ["missions"],
    initial: peekFeatureMap,
  });
  const [chosen, setChosen] = useState<number | null>(initialMissionId);
  useEffect(() => {
    if (initialMissionId !== null) setChosen(initialMissionId);
  }, [initialMissionId]);
  const [viewMode, setViewMode] = useState<ViewMode>("mindmap");
  const [groupingMode, setGroupingMode] = useState<GraphGroupingMode>("auto");
  const [selectedNodeId, setSelectedNodeId] = useState<string | null>(null);
  const [focusTrigger, setFocusTrigger] = useState(0);
  // Truth is keyed by mission; the visible read is derived once the active
  // mission id is known, so a switch to an uncached mission clears the
  // previous mission's banner/report while the new read is in flight.
  const [truthKeyed, setTruthKeyed] = useState<KeyedTruthRead>(EMPTY_KEYED_TRUTH);
  // A backend build head newer than the bundle this page runs: show a clear
  // update notice and ask the service worker to refresh its shell.
  const [buildUpdate, setBuildUpdate] = useState<{ serverHead: string; clientHead: string } | null>(
    null,
  );
  const [mapInfoOpen, setMapInfoOpen] = useState(false);
  const [mindMapFullscreen, setMindMapFullscreen] = useState(false);
  // The columns view filter: all, or one of the 5 closed FeatureTruth states.
  const [truthFilter, setTruthFilter] = useState<FeatureTruthKind | null>(null);
  // Priority / chain-tier focus filter for columns view ("all" | "main" | "p01").
  const [priorityFilter, setPriorityFilter] = useState<"all" | "main" | "p01">("all");
  // Root intent (Rule ①): all capabilities, or the ones one clause derives.
  const [intentFilter, setIntentFilter] = useState<IntentFilter>({ kind: "all" });
  const onOpenCoverage = useCallback(() => onCoverageChange(true), [onCoverageChange]);
  const showMap = useCallback(
    (mode: ViewMode) => {
      setViewMode(mode);
      onCoverageChange(false);
    },
    [onCoverageChange],
  );

  const data = poll.data;
  const mission =
    data?.missions.find((entry) => entry.id === chosen) ?? data?.missions[0] ?? null;
  // The columns view's root-intent slice and its own single-truth counts: a
  // filtered column header must never show the whole mission's totals, while
  // the unfiltered view keeps the server's own counts.
  const intentFeatures = useMemo(
    () => (mission ? featuresForIntent(mission.features, intentFilter) : []),
    [mission, intentFilter],
  );
  const activeIntentClause =
    mission && intentFilter.kind === "clause"
      ? (mission.intent.find((clause) => clause.id === intentFilter.clause_id) ?? null)
      : null;
  const intentMatchedIds = useMemo(
    () => (intentFilter.kind === "clause" ? new Set(intentFeatures.map((f) => f.id)) : null),
    [intentFilter.kind, intentFeatures],
  );
  const intentTruthCounts =
    mission && intentFilter.kind === "all"
      ? mission.graph.single_truth_counts
      : countSingleTruth(intentFeatures);
  const columnFeatures = useMemo(() => {
    const filtered = intentFeatures.filter((f) => {
      if (priorityFilter === "main") return f.priority?.chain === "main";
      if (priorityFilter === "p01") return f.priority?.band === "P0" || f.priority?.band === "P1";
      return true;
    });
    return [...filtered].sort(
      (a, b) => (b.priority?.priority_score ?? -1) - (a.priority?.priority_score ?? -1),
    );
  }, [intentFeatures, priorityFilter]);
  const columnTruthCounts =
    priorityFilter === "all" ? intentTruthCounts : countSingleTruth(columnFeatures);

  // Non-blocking read-only enrichment from `/api/features/truth`: the map
  // renders without it, and the header says when it is missing or vacuous.
  const missionId = mission?.id ?? null;
  const abUrl = missionId !== null ? `/api/scorecard?mission=${missionId}&since=90d` : "/api/scorecard?since=90d";
  const abPoll = useStorePoll(
    `features-ab:${missionId ?? "all"}`,
    (signal) => readApi(abUrl, signal, normalizeScorecardAbScopes),
    60_000,
    { initial: () => peekApi(abUrl, normalizeScorecardAbScopes) },
  );
  const abByFeature = useMemo(() => {
    if (!mission || !abPoll.data) return new Map<string, FeatureAbRollup>();
    const scope =
      abPoll.data.find((s) => s.mission === mission.id) ??
      abPoll.data.find((s) => s.scope === "fleet");
    return scope ? rollupAbByFeature(scope.abExperiments, buildFeatureLookup([mission])) : new Map<string, FeatureAbRollup>();
  }, [mission, abPoll.data]);
  // A clause selected on one mission never filters another mission's map.
  useEffect(() => {
    setIntentFilter((prev) => (prev.kind === "all" ? prev : { kind: "all" }));
  }, [missionId]);
  // Closed contract flag: false only for non-code objectives missions
  // (Mission #2 Media). Legacy payloads omit the field and normalize to true.
  const truthSupported = mission?.truth_supported !== false;
  // Only the slot keyed to the active mission is visible; a slot left over
  // from the previous mission compares unequal and reads as null, clearing
  // the stale banner and every truth panel on the switch render itself.
  const truthRead = visibleTruthRead(truthKeyed, missionId);
  const truthData = truthRead?.kind === "loaded" ? truthRead.truth : null;

  // Version awareness: when the backend build head differs from the head
  // baked into this bundle (both non-empty), refresh the service worker and
  // show a clear reload notice instead of mixing a new API with stale cached
  // PWA JavaScript.
  const serverBuildHead = data?.server_build_head ?? null;
  const cairnProof = data?.cairn_proof ?? null;
  useEffect(() => {
    const decision = buildUpdateDecision(serverBuildHead, CLIENT_BUILD_HEAD);
    if (decision.kind !== "update-available") {
      setBuildUpdate(null);
      return;
    }
    setBuildUpdate({ serverHead: decision.serverHead, clientHead: decision.clientHead });
    requestServiceWorkerUpdate();
  }, [serverBuildHead]);

  useEffect(() => {
    const controller = new AbortController();
    // Non-code missions have no code feature registry: key the slot to an
    // explicit unsupported read and issue NO truth request, so Mission #2's
    // missing registry never paints the red 400 no_features_registry note.
    if (!truthSupported) {
      setTruthKeyed(
        keyedTruthForMission(missionId, {
          kind: "unsupported",
          reason: "mission has no code feature registry",
        }),
      );
      return () => controller.abort();
    }
    // The last read for this mission shows while it is read again. #378's
    // peek cache seeds the keyed slot with a loaded TruthRead; with no cache
    // the slot is re-keyed to this mission carrying no read yet, so the
    // previous mission's truth stays hidden until this fetch settles.
    const kept = peekFeatureTruth(missionId);
    setTruthKeyed(
      keyedTruthForMission(
        missionId,
        kept !== null ? { kind: "loaded", truth: kept } : null,
      ),
    );
    // An abort (mission changed, view left) is no failure: swallow it so it
    // never surfaces as an unhandled rejection. The supported branch above
    // guarantees truth_supported is true; pass the captured mission contract
    // (null before the first map read -> the page-wide truth URL) without
    // adding `mission` to the deps, so the effect does not re-run on every
    // 15s map poll (new mission object identity).
    loadMissionTruth(
      controller.signal,
      mission ? { id: mission.id, truth_supported: mission.truth_supported } : null,
    ).then(
      (next) => {
        if (!controller.signal.aborted) {
          setTruthKeyed(keyedTruthForMission(missionId, next));
        }
      },
      () => {},
    );
    return () => controller.abort();
  }, [missionId, truthSupported]);

  const tree = useMemo(
    () => (mission ? buildFeatureMindMapTree(mission, { groupingMode }) : null),
    [mission, groupingMode],
  );
  const fileIndex = useMemo(
    () => buildFileIndex(mission?.features ?? []),
    [mission?.features],
  );
  const relationIndex = useMemo(
    () => buildRelationIndex(mission?.features ?? []),
    [mission?.features],
  );
  const graphIssues = useMemo(
    () => validateFeatureGraph(mission?.features ?? []),
    [mission?.features],
  );

  // Clear selection if the selected node no longer exists in the active mission tree.
  useEffect(() => {
    if (selectedNodeId && tree && !tree.nodes[selectedNodeId]) {
      setSelectedNodeId(null);
    }
  }, [selectedNodeId, tree]);

  const handleJumpToNode = useCallback((nodeId: string) => {
    setSelectedNodeId(nodeId);
    setFocusTrigger((n) => n + 1);
  }, []);

  const selectedNode = selectedNodeId && tree ? (tree.nodes[selectedNodeId] ?? null) : null;
  const fullscreen = mindMapFullscreen && viewMode === "mindmap" && !coverage;
  const inspectorOpen = selectedNode !== null;

  // Fullscreen belongs to the mind map only: any other view leaves it.
  useEffect(() => {
    if (viewMode !== "mindmap") setMindMapFullscreen(false);
  }, [viewMode]);

  // `Esc` closes the floating inspector, then leaves fullscreen, unless another
  // layer (an open modal, an input that consumed it) already handled the key.
  useEffect(() => {
    if (!fullscreen) return;
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key !== "Escape") return;
      const action = mindMapEscapeAction({
        fullscreen,
        inspectorOpen,
        handledElsewhere:
          event.defaultPrevented ||
          document.querySelector('[aria-modal="true"]') !== null,
      });
      if (action === "none") return;
      event.preventDefault();
      if (action === "close_inspector") setSelectedNodeId(null);
      else setMindMapFullscreen(false);
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [fullscreen, inspectorOpen]);
  const focusFeatureId = selectedNode?.feature?.id ?? null;
  const activeSpine = useMemo(
    () => (mission ? buildActiveSpineModel(mission, relationIndex, focusFeatureId) : null),
    [mission, relationIndex, focusFeatureId],
  );

  const intentBar = mission && mission.intent.length > 0 && (
    <RootIntentBar
      inDrawer
      intent={mission.intent}
      features={mission.features}
      selected={intentFilter}
      onSelect={(filter) => {
        setIntentFilter(filter);
        setMapInfoOpen(false);
      }}
      onFocusCapability={handleJumpToNode}
    />
  );

  const hasMapIssues = Boolean(
    mission &&
      (mission.blocker ||
        mission.backlog_error ||
        mission.mapping.error ||
        graphIssues.length > 0 ||
        mission.graph.single_truth_counts.unverified_live_drift > 0 ||
        truthRead?.kind === "unavailable"),
  );
  const liveUpdatedLabel = data
    ? tr(
        locale,
        `更新于 ${relativeTime(freshAt(data.generated_at_ms, poll.checkedAt), locale)}`,
        `Updated ${relativeTime(freshAt(data.generated_at_ms, poll.checkedAt), locale)}`,
      )
    : tr(locale, "连接中", "Connecting");
  const liveTotal = mission ? mission.features.length : 0;
  const liveReady = mission ? mission.graph.single_truth_counts.live : 0;
  const verifiedReady = mission ? mission.graph.single_truth_counts.verified : 0;
  const truthBadge = (() => {
    if (coverage || truthRead?.kind !== "loaded") return null;
    const t = truthRead.truth;
    const verdict = truthVerdict(t);
    if (verdict.kind === "unchecked") return null;
    const issues = t.counts.enforced_violations + t.purity.counts.error + t.projection.unowned;
    const clean = verdict.kind === "match" && t.purity.clean && t.projection.unowned === 0;
    return (
      <button
        type="button"
        data-testid="wiring-truth-badge"
        onClick={onOpenCoverage}
        title={
          clean
            ? tr(
                locale,
                `全量扫描已通过：${t.graph.files} 个代码文件 / ${t.graph.edges} 条依赖边 · 0 未归属 · 0 违规 · 纯度干净（点击查看覆盖与依赖真值）`,
                `Full scan clean: ${t.graph.files} code files / ${t.graph.edges} edges · 0 unowned · 0 violations · purity clean (open Coverage)`,
              )
            : tr(
                locale,
                `代码接线存在 ${issues} 项问题（违规 ${t.counts.enforced_violations} / 纯度 ${t.purity.counts.error} / 未归属 ${t.projection.unowned}），点击排查`,
                `${issues} wiring issue(s) (violations ${t.counts.enforced_violations} / purity ${t.purity.counts.error} / unowned ${t.projection.unowned})`,
              )
        }
        className={cx(
          "tnum hidden h-6 shrink-0 items-center gap-1 rounded-full px-2 text-caption font-medium transition-opacity hover:opacity-85 xl:inline-flex",
          clean ? TONE_CHIP.ok : TONE_CHIP.warn,
          FOCUS_RING,
        )}
      >
        {clean ? <ShieldCheck size={12} aria-hidden="true" /> : <OctagonAlert size={12} aria-hidden="true" />}
        {clean
          ? tr(locale, `接线已验 · ${t.graph.files} 文件`, `Wired · ${t.graph.files} files`)
          : tr(locale, `接线异常 ${issues}`, `${issues} link issues`)}
      </button>
    );
  })();
  const detailsButton = mission ? (
    <button
      type="button"
      aria-haspopup="dialog"
      data-mindmap-details="true"
      onClick={() => setMapInfoOpen(true)}
      className={cx(
        "tnum inline-flex h-7 shrink-0 items-center gap-1.5 rounded-control px-2 text-caption transition-colors hover:bg-surface-hover pointer-coarse:min-h-11",
        intentFilter.kind === "clause"
          ? "bg-info-tint text-info"
          : "bg-surface text-muted-foreground shadow-hairline hover:text-foreground",
        FOCUS_RING,
      )}
    >
      <ListTree size={13} aria-hidden="true" />
      <span>
        {mission.intent.length > 0
          ? tr(locale, `根意图 ${mission.intent.length}`, `Intent ${mission.intent.length}`)
          : tr(locale, "详情", "Details")}
      </span>
      {liveTotal > 0 && (
        <span
          className={cx(
            "hidden rounded-chip px-1.5 py-px text-micro font-medium sm:inline",
            liveReady > 0
              ? "bg-ok-tint text-success"
              : verifiedReady > 0
                ? "bg-info-tint text-info"
                : "bg-muted text-muted-foreground",
          )}
        >
          {liveReady > 0
            ? verifiedReady > 0
              ? tr(locale, `已上线 ${liveReady} · 已验 ${verifiedReady}/${liveTotal}`, `${liveReady} live · ${verifiedReady}/${liveTotal} verified`)
              : tr(locale, `已上线 ${liveReady}/${liveTotal}`, `${liveReady}/${liveTotal} live`)
            : verifiedReady > 0
              ? tr(locale, `已验证 ${verifiedReady}/${liveTotal}`, `${verifiedReady}/${liveTotal} verified`)
              : tr(locale, `待证明 ${liveTotal}`, `0/${liveTotal} proven`)}
        </span>
      )}
      {mission.unmapped.length > 0 && (
        <span className="hidden sm:inline text-faint-foreground">
          {tr(locale, `· 未映射 ${mission.unmapped.length}`, `· ${mission.unmapped.length} unmapped`)}
        </span>
      )}
      {hasMapIssues && (
        <OctagonAlert size={13} className="text-destructive" aria-label={tr(locale, "查看异常", "View issues")} />
      )}
    </button>
  ) : null;

  return (
    <main className="flex min-h-0 min-w-0 flex-1 flex-col bg-page-canvas">
      {buildUpdate && (
        <div
          role="status"
          data-testid="build-update-notice"
          data-server-head={buildUpdate.serverHead}
          data-client-head={buildUpdate.clientHead}
          className="flex shrink-0 flex-wrap items-center gap-2 border-b border-warning/30 bg-warning/10 px-4 py-2 text-caption text-foreground"
        >
          <RefreshCw size={14} className="shrink-0 text-warning" aria-hidden="true" />
          <span className="min-w-0 flex-1">
            {tr(
              locale,
              `后端已更新到 ${buildUpdate.serverHead.slice(0, 8)}，当前缓存界面为 ${buildUpdate.clientHead.slice(0, 8)}：刷新以加载新版界面。`,
              `The backend is running build ${buildUpdate.serverHead.slice(0, 8)} while this cached shell is ${buildUpdate.clientHead.slice(0, 8)}: reload to load the new UI.`,
            )}
          </span>
          <button
            type="button"
            data-testid="build-update-reload"
            onClick={() => window.location.reload()}
            className={cx(
              "rounded-control bg-primary px-2.5 py-1 text-caption font-medium text-primary-foreground hover:opacity-90",
              FOCUS_RING,
            )}
          >
            {tr(locale, "立即刷新", "Reload now")}
          </button>
          <button
            type="button"
            data-testid="build-update-dismiss"
            onClick={() => setBuildUpdate(null)}
            aria-label={tr(locale, "关闭更新提示", "Dismiss update notice")}
            className={cx(
              "rounded-control px-2 py-1 text-caption text-muted-foreground hover:bg-muted",
              FOCUS_RING,
            )}
          >
            <X size={14} aria-hidden="true" />
          </button>
        </div>
      )}
      <PageHeader
        repeatsNav
        singleRowMobile
        title={
          <h1 className="line-clamp-1 break-words text-body font-semibold text-foreground">
            {tr(locale, "能力地图", "Feature map")}
          </h1>
        }
        leading={
          /* View mode toggle: Mind Map (default) vs Dependencies vs States vs Coverage */
          <div
            className="flex min-w-0 flex-nowrap items-center gap-1 overflow-x-auto [scrollbar-width:none]"
            role="group"
            aria-label={tr(locale, "能力地图视图模式", "Feature map view mode")}
          >
            <button
              type="button"
              onClick={() => showMap("mindmap")}
              aria-pressed={!coverage && viewMode === "mindmap"}
              className={cx(chip(!coverage && viewMode === "mindmap"), "shrink-0", FOCUS_RING)}
            >
              <Network size={13} />
              {tr(locale, "导图", "Mind map")}
            </button>
            <button
              type="button"
              onClick={() => showMap("spine")}
              aria-pressed={!coverage && viewMode === "spine"}
              className={cx(chip(!coverage && viewMode === "spine"), "shrink-0", FOCUS_RING)}
            >
              <GitBranch size={13} />
              {tr(locale, "依赖", "Dependencies")}
            </button>
            <button
              type="button"
              onClick={() => showMap("columns")}
              aria-pressed={!coverage && viewMode === "columns"}
              className={cx(chip(!coverage && viewMode === "columns"), "shrink-0", FOCUS_RING)}
            >
              <LayoutGrid size={13} />
              {tr(locale, "状态", "States")}
            </button>
            <button
              type="button"
              onClick={onOpenCoverage}
              aria-pressed={coverage}
              className={cx(chip(coverage), "shrink-0", FOCUS_RING)}
            >
              <FileSearch size={13} />
              {tr(locale, "覆盖", "Coverage")}
            </button>
          </div>
        }
      >
        {!coverage && data && data.missions.length > 1 && (
          <select
            aria-label={tr(locale, "选择任务", "Choose mission")}
            value={mission?.id ?? ""}
            onChange={(event) => {
              setChosen(Number(event.target.value));
              setSelectedNodeId(null);
              setTruthFilter(null);
              setIntentFilter({ kind: "all" });
            }}
            className={cx(
              "h-7 max-w-[10.5rem] min-w-0 truncate rounded-control bg-surface px-2 text-caption text-foreground shadow-hairline sm:max-w-[14rem]",
              FOCUS_RING,
            )}
          >
            {data.missions.map((entry) => (
              <option key={entry.id} value={entry.id}>
                {`#${entry.id} — ${missionText(entry, locale)}`}
              </option>
            ))}
          </select>
        )}
        {!coverage && cairnProof?.verified_ok && (
          <span data-testid="cairn-proof-badge"
            title={tr(locale, `Cairn 证明离线校验通过：${cairnProof.units} 单元 / ${cairnProof.ops_count} 操作`, `Cairn proof verified offline: ${cairnProof.units} units / ${cairnProof.ops_count} ops`)}
            className={cx("hidden h-6 shrink-0 items-center gap-1 rounded-full px-2 text-caption font-medium sm:inline-flex", TONE_CHIP.ok, FOCUS_RING)}>
            <ShieldCheck size={12} aria-hidden="true" />
            {tr(locale, `Cairn 已验证 · ${cairnProof.units} 单元`, `Cairn verified · ${cairnProof.units} units`)}
          </span>
        )}
        {truthBadge}
        {!coverage && detailsButton}
        {!coverage &&
          (poll.error ? (
            <LiveStatus error={poll.error} label={liveUpdatedLabel} />
          ) : (
            <>
              <span className="hidden lg:inline-flex">
                <LiveStatus error={null} label={liveUpdatedLabel} />
              </span>
              <span
                title={liveUpdatedLabel}
                aria-label={liveUpdatedLabel}
                className="hidden size-2 shrink-0 rounded-full bg-ok-mark sm:inline-flex lg:hidden"
              />
            </>
          ))}
      </PageHeader>

      {!coverage && mission?.blocker && (
        <div className="shrink-0 border-b border-surface-border bg-page-canvas px-3 py-1.5 sm:px-5">
          <MissionBlocker mission={mission} />
        </div>
      )}

      {!coverage && viewMode !== "mindmap" && activeIntentClause && (
        <div className="flex shrink-0 items-center gap-2 border-b border-info/20 bg-info-tint/60 px-3 py-1.5 text-caption text-info sm:px-5">
          <Crosshair size={13} className="shrink-0" aria-hidden="true" />
          <span className="min-w-0 flex-1 truncate font-medium" title={activeIntentClause.statement}>
            {tr(locale, "根意图筛选：", "Root intent: ")}
            {activeIntentClause.statement}
          </span>
          <span className="tnum shrink-0 text-micro opacity-80">
            {tr(locale, `${intentFeatures.length} 项能力`, `${intentFeatures.length} capabilities`)}
          </span>
          <button
            type="button"
            onClick={() => setIntentFilter({ kind: "all" })}
            className={cx(
              "inline-flex shrink-0 items-center gap-1 rounded-chip px-1.5 py-0.5 text-micro font-medium hover:bg-info/15",
              FOCUS_RING,
            )}
          >
            {tr(locale, "清除", "Clear")}
            <X size={11} aria-hidden="true" />
          </button>
        </div>
      )}

      {!coverage && mapInfoOpen && mission && (
        <div className="relative z-[60]">
          <Drawer
            width="max-w-xl"
            header={<h2 className="text-body font-semibold">{tr(locale, "地图详情", "Map details")}</h2>}
            onClose={() => setMapInfoOpen(false)}
          >
            <div className="flex min-h-0 flex-col gap-3 overflow-y-auto overscroll-contain p-4">
              {intentBar}
              <TruthNote read={truthRead} noBacklog={mission.backlog_mode === "none"} />
              <MissionHeaderStack
                mission={mission}
                graphIssues={graphIssues}
                showBlocker={false}
                truthFilter={truthFilter}
                onSelectTruthFilter={viewMode === "spine" || viewMode === "columns" ? setTruthFilter : undefined}
                onOpenCoverage={() => {
                  setMapInfoOpen(false);
                  onOpenCoverage();
                }}
              />
              <UnmappedNotice mission={mission} />
            </div>
          </Drawer>
        </div>
      )}

      {coverage ? (
        <RouteErrorBoundary resetKey="features-coverage" compact>
          <Suspense fallback={<div className="min-h-0 flex-1" />}>
            <CoveragePage readOnly={readOnly} />
          </Suspense>
        </RouteErrorBoundary>
      ) : !data ? (
        <div role="status" className="grid flex-1 place-items-center text-label text-muted-foreground">
          {/* This board's own read failure (issue #622): said here, never as
              the server out of reach. */}
          {poll.freshness?.kind === "subscription_failed"
            ? tr(
                locale,
                `无法读取能力地图：${poll.freshness.reason}`,
                `The feature map could not be read: ${poll.freshness.reason}`,
              )
            : tr(locale, "正在读取能力地图…", "Reading the map…")}
        </div>
      ) : !mission || !tree || !activeSpine ? (
        <div className="grid flex-1 place-items-center px-6 text-center text-label text-muted-foreground">
          {tr(locale, "当前没有包含能力地图的开放任务。", "No open objective mission has a capability map.")}
        </div>
      ) : viewMode === "spine" ? (
        <div
          data-spine-scroll-shell="true"
          className="flex min-h-0 flex-1 flex-col gap-3 overflow-y-auto px-3 py-3 sm:px-5 xl:overflow-y-hidden"
        >
          <div className="flex shrink-0 flex-col gap-3 xl:min-h-0 xl:flex-1 xl:shrink xl:flex-row">
            <ActiveSpineView
              mission={mission}
              model={activeSpine}
              selectedNodeId={selectedNodeId}
              relationIndex={relationIndex}
              truthFilter={truthFilter}
              onSelectTruthFilter={setTruthFilter}
              onSelectFeature={handleJumpToNode}
              onResetFocus={() => setSelectedNodeId(null)}
              onOpenSession={onOpenSession}
            />
            {selectedNode && (
              <InspectorDrawer
                mission={mission}
                node={selectedNode}
                tree={tree}
                fileIndex={fileIndex}
                relationIndex={relationIndex}
                truth={truthData}
                abRollup={selectedNode.feature ? (abByFeature.get(selectedNode.feature.id) ?? null) : null}
                desktopBreakpoint="xl"
                onSelectNode={handleJumpToNode}
                onOpenSession={onOpenSession}
                onClose={() => setSelectedNodeId(null)}
              />
            )}
          </div>
        </div>
      ) : viewMode === "mindmap" ? (
        <div
          data-mindmap-shell="true"
          className={
            fullscreen
              ? "fixed inset-0 z-50 flex flex-col bg-page-canvas"
              : "flex min-h-0 flex-1 flex-col overflow-x-hidden overflow-y-auto"
          }
        >
          <FeatureMindMap
            mission={mission}
            tree={tree}
            relationIndex={relationIndex}
            groupingMode={groupingMode}
            onGroupingModeChange={setGroupingMode}
            selectedNodeId={selectedNodeId}
            onSelectNode={setSelectedNodeId}
            focusTrigger={focusTrigger}
            fullscreen={fullscreen}
            onToggleFullscreen={() => setMindMapFullscreen((on) => !on)}
            fullscreenDetailsButton={fullscreen ? detailsButton : null}
            intentClause={activeIntentClause}
            intentMatchedIds={intentMatchedIds}
            onClearIntentFilter={() => setIntentFilter({ kind: "all" })}
            abByFeature={abByFeature}
            canvasOverlay={
              // The inspector floats over the canvas, in and out of
              // fullscreen: opening it never resizes the map, and the map
              // pans the selected card into the part left in view. A sheet
              // from the bottom on a phone, a panel on the right above.
              selectedNode ? (
                <div
                  data-mindmap-overlay-drawer="true"
                  className="absolute inset-x-0 bottom-0 z-30 flex h-[56%] flex-col overflow-hidden rounded-t-card border-t border-surface-border bg-surface shadow-raised md:inset-x-auto md:inset-y-0 md:right-0 md:h-auto md:w-[400px] md:max-w-[92vw] md:rounded-none md:border-t-0 md:border-l"
                >
                  <FeatureInspector
                    mission={mission}
                    node={selectedNode}
                    tree={tree}
                    fileIndex={fileIndex}
                    relationIndex={relationIndex}
                    truth={truthData}
                    abRollup={selectedNode.feature ? (abByFeature.get(selectedNode.feature.id) ?? null) : null}
                    wideAt="lg"
                    overlay
                    onSelectNode={handleJumpToNode}
                    onOpenSession={onOpenSession}
                    onClose={() => setSelectedNodeId(null)}
                  />
                </div>
              ) : null
            }
          />
        </div>
      ) : (
        <div className="min-h-0 flex-1 overflow-y-auto">
          <div className="mx-auto flex max-w-[1600px] flex-col gap-3 px-3 py-3 sm:px-5">
            <div className="flex flex-wrap items-center gap-2">
              <TruthFilter
                features={columnFeatures}
                counts={columnTruthCounts}
                selected={truthFilter}
                onSelect={setTruthFilter}
              />
              {mission.priority_summary && (
                <div
                  data-priority-filter="true"
                  className="ml-auto inline-flex items-center gap-1 rounded-control bg-surface p-0.5 text-micro shadow-card ring-1 ring-surface-border"
                >
                  {(
                    [
                      ["all", tr(locale, "全部", "All")],
                      [
                        "main",
                        tr(
                          locale,
                          `主线 (${mission.priority_summary.chains.find((c) => c.tier === "main")?.capabilities ?? 0})`,
                          `Main (${mission.priority_summary.chains.find((c) => c.tier === "main")?.capabilities ?? 0})`,
                        ),
                      ],
                      [
                        "p01",
                        `P0/P1 (${mission.priority_summary.p0_count + mission.priority_summary.p1_count})`,
                      ],
                    ] as const
                  ).map(([key, label]) => (
                    <button
                      key={key}
                      type="button"
                      onClick={() => setPriorityFilter(key)}
                      aria-pressed={priorityFilter === key}
                      className={cx(
                        "tnum rounded-chip px-2 py-0.5 font-medium transition-colors",
                        priorityFilter === key
                          ? "bg-surface-selected text-foreground"
                          : "text-muted-foreground hover:text-foreground",
                        FOCUS_RING,
                      )}
                    >
                      {label}
                    </button>
                  ))}
                </div>
              )}
            </div>
            <div className="flex min-w-0 flex-col gap-4 lg:flex-row lg:items-start">
              <div
                className={cx(
                  "grid min-w-0 flex-1 grid-cols-1 gap-3",
                  truthFilter === null && "md:grid-cols-2 xl:grid-cols-5",
                )}
              >
                {groupByTruth(columnFeatures)
                  .filter((column) => truthFilter === null || column.kind === truthFilter)
                  .map((column) => (
                    <section
                      key={column.kind}
                      aria-label={featureTruthLabel(column.kind, locale)}
                      data-truth-column={column.kind}
                      className="flex min-w-0 flex-col gap-3"
                    >
                      <header
                        title={featureTruthBlurb(column.kind, locale)}
                        className={cx(
                          "flex items-center gap-2 rounded-card bg-surface px-3 py-2 shadow-card",
                          column.kind === "unverified_live_drift" && column.features.length > 0 && "ring-1 ring-destructive/30",
                        )}
                      >
                        {column.kind === "unverified_live_drift" ? (
                          <ShieldAlert size={13} className="shrink-0 text-destructive" aria-hidden="true" />
                        ) : (
                          <span className={cx("size-2 rounded-full", column.info.dot)} />
                        )}
                        <h2 className="text-label font-semibold text-foreground">
                          {featureTruthLabel(column.kind, locale)}
                        </h2>
                        <span className="tnum ml-auto text-caption text-muted-foreground">
                          {column.features.length}
                        </span>
                      </header>
                      {column.features.length === 0 ? (
                        <p className="rounded-card border border-dashed border-surface-border px-3 py-3 text-caption text-faint-foreground">
                          {tr(locale, "暂无", "None")}
                        </p>
                      ) : (
                        column.features.map((feature) => (
                          <FeatureCard
                            key={feature.id}
                            feature={feature}
                            mission={mission}
                            selected={selectedNodeId === feature.id}
                            onOpen={() => handleJumpToNode(feature.id)}
                            onOpenSession={onOpenSession}
                          />
                        ))
                      )}
                    </section>
                  ))}
              </div>
              {selectedNode && (
                <div className="lg:sticky lg:top-0">
                  <InspectorDrawer
                    mission={mission}
                    node={selectedNode}
                    tree={tree}
                    fileIndex={fileIndex}
                    relationIndex={relationIndex}
                    truth={truthData}
                    abRollup={selectedNode.feature ? (abByFeature.get(selectedNode.feature.id) ?? null) : null}
                    onSelectNode={handleJumpToNode}
                    onOpenSession={onOpenSession}
                    onClose={() => setSelectedNodeId(null)}
                  />
                </div>
              )}
            </div>
          </div>
        </div>
      )}
    </main>
  );
}

/** The columns filter: all, or one of the 5 closed FeatureTruth states. */
function TruthFilter({
  features,
  counts,
  selected,
  onSelect,
}: {
  features: Feature[];
  counts: SingleTruthCounts;
  selected: FeatureTruthKind | null;
  onSelect: (next: FeatureTruthKind | null) => void;
}) {
  const { locale } = useLocale();
  const options: Array<{ id: FeatureTruthKind | null; label: string; total: number }> = [
    { id: null, label: tr(locale, "全部", "All"), total: features.length },
    ...FEATURE_TRUTH_KINDS.map((kind) => ({
      id: kind,
      label: featureTruthLabel(kind, locale),
      total: counts[kind],
    })),
  ];
  return (
    <div role="group" aria-label={tr(locale, "单一真值状态筛选", "Single-truth state filter")} className="flex flex-wrap gap-1.5">
      {options.map((option) => {
        const on = selected === option.id;
        const isDriftAlert = option.id === "unverified_live_drift" && option.total > 0;
        return (
          <button
            key={option.id ?? "all"}
            type="button"
            aria-pressed={on}
            onClick={() => onSelect(option.id)}
            className={cx(
              chip(on),
              isDriftAlert && !on && "bg-fail-tint text-destructive ring-1 ring-inset ring-destructive/30",
              FOCUS_RING,
            )}
          >
            {option.id && (
              <span className={cx("size-1.5 rounded-full", TRUTH_INFO[option.id].dot)} />
            )}
            {option.label}
            <span className="tnum ml-1">{option.total}</span>
          </button>
        );
      })}
    </div>
  );
}

/** Above every view: the mission's real problems (only when there are any),
 * then its visual executive status head. */
function MissionHeaderStack({
  mission,
  graphIssues,
  onOpenCoverage,
  showBlocker = true,
  truthFilter = null,
  onSelectTruthFilter,
}: {
  mission: FeatureMission;
  graphIssues: GraphValidationIssue[];
  onOpenCoverage: () => void;
  showBlocker?: boolean;
  truthFilter?: FeatureTruthKind | null;
  onSelectTruthFilter?: (next: FeatureTruthKind | null) => void;
}) {
  return (
    <>
      {showBlocker && mission.blocker && <MissionBlocker mission={mission} />}
      {mission.backlog_error && <BacklogError mission={mission} />}
      {mission.mapping.error && <MappingError mission={mission} />}
      <MissionHead
        mission={mission}
        graphIssues={graphIssues}
        onOpenCoverage={onOpenCoverage}
        truthFilter={truthFilter}
        onSelectTruthFilter={onSelectTruthFilter}
      />
    </>
  );
}

function InspectorDrawer({
  mission,
  node,
  tree,
  fileIndex,
  relationIndex,
  truth,
  abRollup = null,
  desktopBreakpoint = "lg",
  onSelectNode,
  onOpenSession,
  onClose,
}: {
  mission: FeatureMission;
  node: MindMapTreeNode;
  tree: FeatureMindMapTree;
  fileIndex: FileIndex;
  relationIndex: RelationIndex;
  truth: FeatureTruthResponse | null;
  abRollup?: FeatureAbRollup | null;
  desktopBreakpoint?: "lg" | "xl";
  onSelectNode: (nodeId: string) => void;
  onOpenSession: (sessionId: string) => void;
  onClose: () => void;
}) {
  // Stacked under the columns on a narrow screen, a newly opened inspector
  // would sit out of sight: bring it into view (a no-op beside the columns).
  const ref = useRef<HTMLDivElement | null>(null);
  useEffect(() => {
    const el = ref.current;
    if (!el) return;
    const box = el.getBoundingClientRect();
    if (box.top >= 0 && box.top < window.innerHeight - 80) return;
    el.scrollIntoView({ block: "start", behavior: "smooth" });
  }, [node.id]);
  return (
    <div
      ref={ref}
      className={cx(
        "flex min-h-[320px] max-h-[55vh] scroll-mt-3 flex-col overflow-hidden rounded-card border border-surface-border shadow-card",
        desktopBreakpoint === "xl"
          ? "shrink-0 xl:min-h-0 xl:max-h-none xl:shrink-0"
          : "lg:min-h-0 lg:max-h-none",
      )}
    >
      <FeatureInspector
        mission={mission}
        node={node}
        tree={tree}
        fileIndex={fileIndex}
        relationIndex={relationIndex}
        truth={truth}
        abRollup={abRollup}
        wideAt={desktopBreakpoint}
        onSelectNode={onSelectNode}
        onOpenSession={onOpenSession}
        onClose={onClose}
      />
    </div>
  );
}

const UNMAPPED_PREVIEW_LIMIT = 10;

function UnmappedNotice({ mission }: { mission: FeatureMission }) {
  const { locale } = useLocale();
  const [expanded, setExpanded] = useState(false);
  useEffect(() => {
    setExpanded(false);
  }, [mission.id]);
  if (mission.unmapped.length === 0) return null;
  const count = mission.unmapped.length;
  const overflow = count > UNMAPPED_PREVIEW_LIMIT;
  const shown =
    expanded || !overflow ? mission.unmapped : mission.unmapped.slice(0, UNMAPPED_PREVIEW_LIMIT);
  const remaining = count - UNMAPPED_PREVIEW_LIMIT;
  return (
    <div className="flex shrink-0 flex-wrap items-baseline gap-x-1.5 gap-y-1 rounded-card border border-surface-border bg-surface px-3 py-2 text-caption text-muted-foreground">
      <span className="font-medium text-foreground">
        {tr(
          locale,
          `${count} 个目标尚未映射到任何能力：`,
          `${count} objective${count === 1 ? "" : "s"} not in the mapping:`,
        )}
      </span>
      <span className="min-w-0 break-words">
        {shown.map((objective) => objectiveName(mission.id, objective.id)).join(", ")}
      </span>
      {overflow && (
        <button
          type="button"
          onClick={() => setExpanded((prev) => !prev)}
          className={cx(
            "shrink-0 rounded-chip px-1.5 py-px text-caption font-medium text-info hover:underline",
            FOCUS_RING,
          )}
        >
          {expanded
            ? tr(locale, "收起", "Show less")
            : tr(locale, `展开其余 ${remaining} 个`, `Show ${remaining} more`)}
        </button>
      )}
    </div>
  );
}

function MissionBlocker({ mission }: { mission: FeatureMission }) {
  const { locale } = useLocale();
  const blocker = mission.blocker;
  if (!blocker) return null;
  const isStaleMainRed = blocker.kind === "main_red" && blocker.stale;
  const failures = blocker.failures.slice(0, 3);
  const extraFailures = Math.max(0, blocker.failure_count - failures.length);
  return (
    <div
      data-mission-blocker={blocker.kind}
      data-blocker-stale={blocker.stale ? "true" : "false"}
      className={cx(
        "flex shrink-0 items-start gap-3 rounded-card border px-4 py-2.5",
        isStaleMainRed
          ? "border-warning/30 bg-wait-tint"
          : "border-destructive/30 bg-fail-tint",
      )}
    >
      <OctagonAlert
        size={16}
        className={cx("mt-0.5 shrink-0", isStaleMainRed ? "text-warning" : "text-destructive")}
      />
      <div className="min-w-0 flex-1 text-label text-foreground">
        <div>{blockerText(blocker, locale)}</div>
        {failures.length > 0 && (
          <div className="mt-0.5 truncate font-mono text-caption text-muted-foreground">
            {failures.join(" · ")}
            {extraFailures > 0 ? ` (+${extraFailures})` : ""}
          </div>
        )}
      </div>
    </div>
  );
}

function BacklogError({ mission }: { mission: FeatureMission }) {
  const { locale } = useLocale();
  return (
    <div className="flex shrink-0 items-start gap-3 rounded-card border border-warning/30 bg-wait-tint px-4 py-2.5">
      <OctagonAlert size={16} className="mt-0.5 shrink-0 text-warning" />
      <div className="min-w-0 break-words text-label text-foreground">
        {backlogExplanation(mission, locale)}
        {tr(locale, "：", ": ")}
        <span className="font-mono text-caption">{mission.backlog_error}</span>
      </div>
    </div>
  );
}

function MappingError({ mission }: { mission: FeatureMission }) {
  const { locale } = useLocale();
  return (
    <div className="flex shrink-0 items-start gap-3 rounded-card border border-warning/30 bg-wait-tint px-4 py-2.5">
      <OctagonAlert size={16} className="mt-0.5 shrink-0 text-warning" />
      <div className="min-w-0 break-words text-label text-foreground">
        {tr(
          locale,
          `映射文件 ${mission.mapping.path ?? ""} 无法读取，因此改为逐条展示 backlog 目标：`,
          `The mapping ${mission.mapping.path ?? ""} could not be read, so each backlog objective is shown instead: `,
        )}
        <span className="font-mono text-caption">{mission.mapping.error}</span>
      </div>
    </div>
  );
}

function verdictTone(verdict: MissionStatusVerdictKind): string {
  switch (verdict) {
    case "all_live":
      return "bg-ok-tint text-success";
    case "partial_live":
      return "bg-info-tint text-info";
    case "baseline_pending":
      return "bg-wait-tint text-warning";
    case "drift":
    case "blocked":
      return "bg-fail-tint text-destructive";
    case "undefined_only":
    case "empty":
      return "bg-muted text-muted-foreground";
  }
}

/** The mission's scannable status strip: verdict, interactive 5-state bar,
 * plain-language diagnosis, and alerts only when active. */
function MissionHead({
  mission,
  graphIssues,
  onOpenCoverage,
  truthFilter,
  onSelectTruthFilter,
}: {
  mission: FeatureMission;
  graphIssues: GraphValidationIssue[];
  onOpenCoverage: () => void;
  truthFilter: FeatureTruthKind | null;
  onSelectTruthFilter?: (next: FeatureTruthKind | null) => void;
}) {
  const { locale } = useLocale();
  const counts = mission.counts;
  const truthCounts = mission.graph.single_truth_counts;
  const rootProof = mission.graph.single_truth_root_proof_hash;
  const name = missionText(mission, locale);
  const issues = graphIssues.length;
  const summary = useMemo(() => deriveMissionStatusSummary(mission), [mission]);

  const toggleTruth = (kind: FeatureTruthKind) => {
    if (!onSelectTruthFilter) return;
    onSelectTruthFilter(truthFilter === kind ? null : kind);
  };

  const countPill = (
    kind: FeatureTruthKind,
    text: string,
    baseClass: string,
    extraData?: Record<string, string>,
  ) => {
    const active = truthFilter === kind;
    const interactive = Boolean(onSelectTruthFilter);
    const sharedClass = cx(
      "tnum inline-flex items-center gap-1 rounded-chip px-1.5 py-px transition-colors",
      baseClass,
      interactive && "cursor-pointer hover:opacity-90 pointer-coarse:min-h-11 pointer-coarse:px-2.5",
      active && "ring-2 ring-ring font-semibold",
      interactive && FOCUS_RING,
    );
    if (interactive) {
      return (
        <button
          key={kind}
          type="button"
          onClick={() => toggleTruth(kind)}
          aria-pressed={active}
          data-truth-count={kind}
          title={`${featureTruthBlurb(kind, locale)}${tr(locale, "\n点击筛选/取消筛选", "\nClick to filter")}`}
          className={sharedClass}
          {...extraData}
        >
          {kind === "unverified_live_drift" && <ShieldAlert size={11} aria-hidden="true" />}
          {text}
        </button>
      );
    }
    return (
      <span
        key={kind}
        data-truth-count={kind}
        title={featureTruthBlurb(kind, locale)}
        className={sharedClass}
        {...extraData}
      >
        {kind === "unverified_live_drift" && <ShieldAlert size={11} aria-hidden="true" />}
        {text}
      </span>
    );
  };

  return (
    <Card className="shrink-0 px-4 py-3">
      <div className="flex flex-col gap-2.5">
        <div data-mission-head="true" className="flex min-w-0 flex-wrap items-center gap-x-2.5 gap-y-1.5">
          <p
            className="min-w-0 flex-1 basis-[220px] truncate text-body font-semibold text-foreground"
            title={name === mission.text ? name : `${name}\n${mission.text}`}
          >
            <span className="tnum mr-1.5 font-normal text-faint-foreground">#{mission.id}</span>
            {name}
          </p>
          <span
            data-mission-verdict={summary.verdict}
            className={cx(
              "tnum inline-flex shrink-0 items-center rounded-chip px-2 py-0.5 text-micro font-semibold",
              verdictTone(summary.verdict),
            )}
          >
            {locale === "zh" ? summary.badgeZh : summary.badgeEn}
          </span>
          <div data-single-truth-summary="true" className="flex shrink-0 flex-wrap items-center gap-1.5 text-caption">
            {countPill(
              "live",
              tr(locale, `已上线 ${truthCounts.live}/${counts.features}`, `Live ${truthCounts.live}/${counts.features}`),
              truthCounts.live > 0 ? "bg-ok-tint text-success" : "bg-muted text-muted-foreground",
            )}
            {truthCounts.verified > 0 &&
              countPill(
                "verified",
                tr(locale, `已验证 ${truthCounts.verified}`, `Verified ${truthCounts.verified}`),
                "bg-info-tint text-info",
              )}
            {truthCounts.unproven > 0 &&
              countPill(
                "unproven",
                tr(locale, `待证明 ${truthCounts.unproven}`, `Unproven ${truthCounts.unproven}`),
                "bg-wait-tint text-warning",
              )}
            {truthCounts.undefined > 0 &&
              countPill(
                "undefined",
                tr(locale, `未定义 ${truthCounts.undefined}`, `Undefined ${truthCounts.undefined}`),
                "bg-idle-tint text-muted-foreground",
              )}
            {truthCounts.unverified_live_drift > 0 &&
              countPill(
                "unverified_live_drift",
                tr(
                  locale,
                  `${truthCounts.unverified_live_drift} 处未验漂移`,
                  `${truthCounts.unverified_live_drift} unverified drift`,
                ),
                "bg-fail-tint font-medium text-destructive",
                { "data-drift-warning": "true" },
              )}
            {mission.gate_rejections > 0 && (
              <span
                className="tnum rounded-chip bg-wait-tint px-1.5 py-px text-warning"
                title={tr(locale, "近期门禁驳回累计次数", "Recent gate rejection count")}
              >
                {tr(locale, `门禁驳回 ${mission.gate_rejections} 次`, `${mission.gate_rejections} gate reject`)}
              </span>
            )}
            {rootProof && (
              <span
                data-single-truth-root-proof="true"
                title={rootProof}
                className="inline-flex items-center gap-1 font-mono text-micro text-faint-foreground"
              >
                <ShieldCheck size={11} aria-hidden="true" />
                {tr(locale, `根证明 ${rootProof.slice(0, 15)}…`, `Root ${rootProof.slice(0, 15)}…`)}
              </span>
            )}
            {mission.mapping.live && mission.mapping.head && (
              <span data-mapping-live="true" title={`${mission.mapping.path} @ ${mission.mapping.head}`}
                className="font-mono text-micro text-faint-foreground">
                main {mission.mapping.head.slice(0, 12)}
              </span>
            )}
            {counts.blocked > 0 && (
              <span className="tnum rounded-chip bg-fail-tint px-1.5 py-px text-destructive">
                {tr(locale, `${counts.blocked} 个阻塞`, `${counts.blocked} blocked`)}
              </span>
            )}
            {counts.unowned > 0 && (
              <span className="tnum rounded-chip bg-wait-tint px-1.5 py-px text-warning">
                {tr(locale, `${counts.unowned} 个待认领`, `${counts.unowned} unowned`)}
              </span>
            )}
            {issues > 0 && (
              <button
                type="button"
                onClick={onOpenCoverage}
                title={graphIssues[0].message}
                className={cx(
                  "tnum inline-flex items-center gap-1 rounded-chip bg-wait-tint px-1.5 py-px text-warning hover:underline",
                  FOCUS_RING,
                )}
              >
                <OctagonAlert size={11} aria-hidden="true" />
                {tr(locale, `${issues} 个依赖问题`, `${issues} link issue${issues === 1 ? "" : "s"}`)}
              </button>
            )}
          </div>
        </div>

        <MissionEvidenceLine mission={mission} locale={locale} />

        {summary.total > 0 && (
          <div className="flex flex-col gap-1">
            <div className="flex items-center gap-2.5">
              <div
                data-mission-progress-bar="true"
                className="flex h-2 min-w-0 flex-1 overflow-hidden rounded-full bg-inset"
                role={onSelectTruthFilter ? "group" : undefined}
                aria-label={tr(locale, "能力状态分布条", "Capability status breakdown")}
              >
                {summary.segments.map((segment) => {
                  const active = truthFilter === segment.kind;
                  const segTitle = `${featureTruthLabel(segment.kind, locale)}: ${segment.count}/${summary.total} (${segment.pct}%)`;
                  const segClass = cx(
                    "h-full min-w-[6px] transition-opacity",
                    TRUTH_BAR_TONE[segment.kind],
                    truthFilter !== null && !active && "opacity-35",
                  );
                  if (onSelectTruthFilter) {
                    return (
                      <button
                        key={segment.kind}
                        type="button"
                        onClick={() => toggleTruth(segment.kind)}
                        style={{ width: `${segment.pct}%` }}
                        title={segTitle}
                        aria-label={segTitle}
                        aria-pressed={active}
                        className={cx(segClass, "cursor-pointer hover:opacity-85", FOCUS_RING)}
                      />
                    );
                  }
                  return (
                    <div
                      key={segment.kind}
                      style={{ width: `${segment.pct}%` }}
                      title={segTitle}
                      className={segClass}
                    />
                  );
                })}
              </div>
              <span className="tnum shrink-0 text-micro font-medium text-muted-foreground">
                {truthCounts.live > 0
                  ? `${summary.livePct}% ${tr(locale, "已上线", "Live")}`
                  : truthCounts.verified > 0
                    ? `${summary.verifiedPlusLivePct}% ${tr(locale, "已验", "Verified")}`
                    : `0% ${tr(locale, "已上线", "Live")}`}
              </span>
            </div>

            <div className="flex flex-wrap items-center gap-2 text-micro text-muted-foreground">
              <p className="min-w-0 flex-1 truncate" title={locale === "zh" ? summary.headlineZh : summary.headlineEn}>
                {locale === "zh" ? summary.headlineZh : summary.headlineEn}
              </p>
              {truthFilter !== null && onSelectTruthFilter && (
                <button
                  type="button"
                  onClick={() => onSelectTruthFilter(null)}
                  className={cx(
                    "inline-flex shrink-0 items-center gap-1 rounded-chip bg-surface-selected px-1.5 py-px text-micro font-medium text-foreground hover:bg-surface-hover",
                    FOCUS_RING,
                  )}
                >
                  {tr(locale, `已筛：${featureTruthLabel(truthFilter, locale)} · 显示全部`, `Filtered: ${featureTruthLabel(truthFilter, locale)} · Reset`)}
                  <X size={10} aria-hidden="true" />
                </button>
              )}
            </div>
          </div>
        )}
      </div>
    </Card>
  );
}

/** A capability in its state column: what it is and what needs a look.
 * The whole card opens the inspector, which holds the evidence. */
function FeatureCard({
  feature,
  mission,
  selected,
  onOpen,
  onOpenSession,
}: {
  feature: Feature;
  mission: FeatureMission;
  selected: boolean;
  onOpen: () => void;
  onOpenSession: (sessionId: string) => void;
}) {
  const { locale } = useLocale();
  const title = featureTitle(feature, locale);
  const summary = featureSummary(feature, locale);
  return (
    <Card
      className={cx(
        "relative flex min-w-0 flex-col gap-2 px-4 py-3 transition-shadow hover:shadow-raised",
        selected && "ring-2 ring-ring",
      )}
    >
      <div className="flex min-w-0 items-start gap-2">
        <h3 className="min-w-0 flex-1 text-body font-semibold leading-snug text-foreground">
          <button
            type="button"
            onClick={onOpen}
            aria-pressed={selected}
            title={title === feature.title ? undefined : feature.title}
            className={cx(
              "text-left after:absolute after:inset-0 after:rounded-card after:content-['']",
              FOCUS_RING,
            )}
          >
            {title}
          </button>
        </h3>
        {feature.priority && (
          <span
            data-priority-band={feature.priority.band}
            title={tr(
              locale,
              `重要性 ${feature.priority.priority_score} 分 (${CHAIN_TIER_LABEL[feature.priority.chain].zh})`,
              `Priority ${feature.priority.priority_score} (${CHAIN_TIER_LABEL[feature.priority.chain].en})`,
            )}
            className={cx(
              "tnum inline-flex shrink-0 items-center gap-0.5 rounded-chip px-1.5 py-px font-mono text-micro font-semibold ring-1 ring-inset",
              PRIORITY_BAND_STYLE[feature.priority.band],
            )}
          >
            {feature.priority.band}
            {feature.priority.chain === "main" && (
              <span className="font-sans font-medium opacity-85">·{CHAIN_TIER_LABEL.main[locale]}</span>
            )}
          </span>
        )}
        {feature.unowned && (
          <span
            title={tr(locale, "没有在途任务且未上线：目前无人负责", "No task in flight and not live: nobody is working on it")}
            className="inline-flex shrink-0 items-center gap-1 text-micro text-faint-foreground"
          >
            <UserRoundX size={10} aria-hidden="true" /> {tr(locale, "待认领", "Unowned")}
          </span>
        )}
      </div>
      {summary && <p className="line-clamp-2 text-caption text-muted-foreground">{summary}</p>}
      <FeatureTruthCardMeta feature={feature} locale={locale} />
      <FeatureReleaseEvidenceLine feature={feature} locale={locale} />
      {feature.blocked && (
        <p className="rounded-control bg-fail-tint px-2 py-1 text-micro text-destructive">
          {blockerText(feature.blocked, locale)}
        </p>
      )}
      <OwnerLine feature={feature} onOpenSession={onOpenSession} />
      {feature.gaps.length > 0 && (
        <div className="flex flex-wrap gap-1">
          {feature.gaps.map((gap) => (
            <span
              key={gap.kind + gap.objectives.join(",")}
              title={gap.detail ?? undefined}
              className="rounded-chip bg-wait-tint px-1.5 py-px text-micro text-warning"
            >
              {gapText(gap, mission.id, locale)}
            </span>
          ))}
        </div>
      )}
    </Card>
  );
}

/** The four evidence kinds on one line, each named: deploy version,
 *  task-line baseline, verification source, runtime observation. A missing
 *  runtime reading says unknown, never "failed". */
function FeatureReleaseEvidenceLine({
  feature,
  locale,
}: {
  feature: Feature;
  locale: "zh" | "en";
}) {
  const ev = feature.release_evidence;
  const deploy = ev.deploy;
  const baseline = ev.baseline;
  const baselineTag = baseline
    ? locale === "zh"
      ? `（${baselineTtlLabel(baseline, locale)}）`
      : ` (${baselineTtlLabel(baseline, locale)})`
    : "";
  const runtime =
    ev.runtime.state === "unknown"
      ? ev.runtime.stale
        ? tr(locale, "运行观测：未知（已过期）", "runtime: unknown (expired)")
        : tr(locale, "运行观测：未知", "runtime: unknown")
      : ev.runtime.state === "red"
        ? tr(locale, "运行观测：异常", "runtime: red")
        : tr(locale, "运行观测：正常", "runtime: healthy");
  return (
    <p
      data-release-evidence="true"
      data-runtime-state={ev.runtime.state}
      className="flex flex-wrap items-center gap-x-2 gap-y-0.5 font-mono text-micro text-faint-foreground"
    >
      <span>
        {deploy
          ? tr(
              locale,
              `部署 #${deploy.event ?? "?"}@${(deploy.head ?? "").slice(0, 8)}`,
              `deploy #${deploy.event ?? "?"}@${(deploy.head ?? "").slice(0, 8)}`,
            )
          : tr(locale, "部署：无", "deploy: none")}
      </span>
      <span>
        {baseline
          ? tr(
              locale,
              `基线 ${baseline.commit.slice(0, 8)}${baselineTag}`,
              `baseline ${baseline.commit.slice(0, 8)}${baselineTag}`,
            )
          : tr(locale, "基线：无", "baseline: none")}
      </span>
      <span>
        {tr(
          locale,
          `验证：${ev.verification.source === "none" ? "无" : ev.verification.source === "gate" ? "门禁" : ev.verification.source}`,
          `proof: ${ev.verification.source}`,
        )}
      </span>
      <span
        className={
          ev.runtime.state === "red"
            ? "text-destructive"
            : ev.runtime.state === "healthy"
              ? "text-success"
              : undefined
        }
      >
        {runtime}
      </span>
    </p>
  );
}

/** A mission's four evidence kinds, kept apart from its capability verdicts:
 *  deploy version, task-line baseline, verification counts/source, runtime. */
function MissionEvidenceLine({
  mission,
  locale,
}: {
  mission: FeatureMission;
  locale: "zh" | "en";
}) {
  const ev = mission.release_evidence;
  const deploy = ev.deploy;
  const baseline = ev.baseline;
  const runtime = ev.runtime;
  const failureCount = runtime.failures?.length ?? 0;
  const runtimeText =
    runtime.state === "unknown"
      ? tr(locale, "运行观测：未知", "runtime: unknown")
      : runtime.state === "red"
        ? tr(
            locale,
            `运行观测：异常${runtime.scenario ? `（${runtime.scenario}${failureCount ? `，${failureCount} 项失败` : ""}）` : failureCount ? `（${failureCount} 项失败）` : ""}`,
            `runtime: red${runtime.scenario ? ` (${runtime.scenario}${failureCount ? `, ${failureCount} failures` : ""})` : failureCount ? ` (${failureCount} failures)` : ""}`,
          )
        : tr(locale, "运行观测：正常", "runtime: healthy");
  return (
    <div
      data-mission-release-evidence="true"
      className="flex flex-wrap items-center gap-x-3 gap-y-0.5 font-mono text-micro text-faint-foreground"
    >
      <span data-evidence-kind="deploy">
        {deploy
          ? tr(
              locale,
              `部署 #${deploy.event ?? "?"}@${(deploy.head ?? "").slice(0, 8)}`,
              `deploy #${deploy.event ?? "?"}@${(deploy.head ?? "").slice(0, 8)}`,
            )
          : tr(locale, "部署：无记录", "deploy: none")}
      </span>
      <span data-evidence-kind="baseline">
        {baseline
          ? tr(
              locale,
              `基线 ${baseline.commit.slice(0, 8)}（${baselineTtlLabel(baseline, locale)}）`,
              `baseline ${baseline.commit.slice(0, 8)} (${baselineTtlLabel(baseline, locale)})`,
            )
          : tr(locale, "基线：无", "baseline: none")}
      </span>
      <span data-evidence-kind="verification">
        {tr(
          locale,
          `验证：${ev.verification.state === "verified" ? "已验证" : ev.verification.state === "failed" ? "未通过" : ev.verification.state === "stale" ? "已过期" : ev.verification.state === "unverified" ? "未验证" : ev.verification.state}`,
          `verification: ${ev.verification.state}`,
        )}
        {ev.verification.source !== "none"
          ? ` · ${locale === "zh" && ev.verification.source === "gate" ? "门禁" : ev.verification.source}`
          : ""}
      </span>
      <span
        data-evidence-kind="runtime"
        data-runtime-state={runtime.state}
        className={runtime.state === "red" ? "text-destructive" : undefined}
      >
        {runtimeText}
      </span>
    </div>
  );
}

function FeatureTruthCardMeta({
  feature,
  locale,
}: {
  feature: Feature;
  locale: "zh" | "en";
}) {
  const st = feature.single_truth;
  switch (st.kind) {
    case "live":
      return (
        <p
          className="flex flex-wrap items-center gap-x-2 gap-y-0.5 font-mono text-micro text-faint-foreground"
          title={`${st.commit}\n${st.proof_hash}`}
        >
          <span>{st.commit.slice(0, 8)}</span>
          <span className="tnum">deploy #{st.deploy_event}</span>
          <span className="truncate">{st.proof_hash.slice(0, 15)}…</span>
        </p>
      );
    case "verified":
      return (
        <p
          className="flex flex-wrap items-center gap-x-2 gap-y-0.5 font-mono text-micro text-faint-foreground"
          title={`${st.commit}\n${st.proof_hash}`}
        >
          <span>{st.commit.slice(0, 8)}</span>
          <span className="truncate">{st.proof_hash.slice(0, 15)}…</span>
        </p>
      );
    case "unverified_live_drift":
      return (
        <p
          data-drift-warning="true"
          className="flex items-start gap-1.5 rounded-control bg-fail-tint px-2 py-1 text-micro text-destructive"
          title={st.reason}
        >
          <ShieldAlert size={12} className="mt-0.5 shrink-0" aria-hidden="true" />
          <span className="min-w-0 line-clamp-2">
            {st.deploy_event > 0 ? `#${st.deploy_event} · ` : ""}
            {humanizeTruthReason(st.reason, locale)}
          </span>
        </p>
      );
    case "unproven": {
      const missingCount = st.missing_children?.length ?? 0;
      const depsCount = st.unverified_dependencies?.length ?? 0;
      return (
        <div className="flex flex-col gap-0.5 text-micro text-muted-foreground">
          {st.cause && (
            <p className="text-warning" data-evidence-gap={st.cause}>
              {evidenceGapLabel(st.cause, locale)}
            </p>
          )}
          <p className="line-clamp-2" title={st.reason}>
            {humanizeTruthReason(st.reason, locale)}
          </p>
          {st.cause && (
            <p className="line-clamp-2 text-faint-foreground" title={st.next_step}>
              {tr(locale, "下一步：", "Next: ")}
              {evidenceGapNextStep(st.cause, locale, st.next_step)}
            </p>
          )}
          {(missingCount > 0 || depsCount > 0) && (
            <p className="tnum text-warning">
              {missingCount > 0
                ? tr(locale, `缺子验证 ${missingCount} 项`, `${missingCount} unproven child`)
                : ""}
              {missingCount > 0 && depsCount > 0 ? " · " : ""}
              {depsCount > 0
                ? tr(locale, `未验依赖 ${depsCount} 项`, `${depsCount} unproven dep`)
                : ""}
            </p>
          )}
        </div>
      );
    }
    case "undefined":
      return (
        <p className="text-micro text-faint-foreground">
          {tr(locale, "未声明验证规约", "No verification spec")}
        </p>
      );
  }
}

function OwnerLine({
  feature,
  onOpenSession,
}: {
  feature: Feature;
  onOpenSession: (sessionId: string) => void;
}) {
  const owner = feature.owner;
  const last = feature.last_owner;
  const session = owner?.session_id ?? last?.session_id ?? null;
  const { locale } = useLocale();
  const theText =
    ownerText(owner) ??
    (last ? `${tr(locale, "最近负责人：", "Last: ")}${ownerText(last) ?? ""}` : null);
  if (theText === null) return null;
  return (
    <p className="flex min-w-0 items-center gap-1 text-micro text-faint-foreground">
      <span className="truncate">{theText}</span>
      {session && (
        <button
          type="button"
          onClick={() => onOpenSession(session)}
          className={cx(
            "relative z-10 inline-flex shrink-0 items-center gap-0.5 rounded-chip px-1 text-micro text-info hover:underline",
            FOCUS_RING,
          )}
        >
          {tr(locale, "会话", "Session")} <ArrowUpRight size={10} aria-hidden="true" />
        </button>
      )}
    </p>
  );
}

/** The header's word on the dependency checks behind the map: shown only
 *  when there is no report to stand on (the read failed), the report
 *  checked nothing (zero code units analysed), or the active mission is a
 *  non-code objectives mission with no registry to check. */
function TruthNote({ read, noBacklog }: { read: TruthRead | null; noBacklog: boolean }) {
  const { locale } = useLocale();
  if (read === null) return null;
  if (read.kind === "unsupported") {
    const text = noBacklog
      ? tr(locale, "main 上尚无特性注册表：由同步任务生成", "No feature registry on main yet: a sync task generates one")
      : tr(
          locale,
          "非代码任务：未配置代码特性注册表，依赖校验不适用",
          "Non-code mission: no code feature registry configured; dependency checks do not apply",
        );
    return (
      <span
        data-testid="feature-truth-note"
        data-truth="unsupported"
        title={text}
        className="max-w-[22rem] truncate rounded-chip bg-muted px-2 py-0.5 text-micro text-muted-foreground"
      >
        {text}
      </span>
    );
  }
  const text =
    read.kind === "unavailable"
      ? tr(locale, `依赖校验不可用：${read.reason}`, `Dependency checks unavailable: ${read.reason}`)
      : truthVerdict(read.truth).kind === "unchecked"
        ? tr(locale, "依赖未校验：本部署分析了 0 个代码单元", "Dependencies not checked: 0 code units")
        : null;
  if (text === null) return null;
  return (
    <span
      data-testid="feature-truth-note"
      title={text}
      className="max-w-full truncate rounded-chip bg-muted px-2 py-0.5 text-micro text-muted-foreground sm:max-w-[24rem]"
    >
      {text}
    </span>
  );
}
