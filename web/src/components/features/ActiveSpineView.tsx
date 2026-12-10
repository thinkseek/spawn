import { ArrowLeft, ArrowRight, ArrowUpRight, ChevronDown, ChevronUp, Crosshair, GitBranch, LayoutGrid, RotateCcw, ShieldAlert, ShieldCheck } from "lucide-react";
import { useMemo, useState } from "react";

import type { Feature, FeatureLocale, FeatureMission, FeatureTruthKind } from "../../features";
import { TRUTH_INFO, featureSummary, featureTitle, featureTruthDetail, featureTruthLabel, objectiveName } from "../../features";
import type { ActiveSpineModel, ActiveSpineNode, RelationIndex, SpineDependencyNode, SpineWorkSignal } from "../../featuresGraph";
import { buildRelationIndex, spineLinkText, spineWorkSignalText } from "../../featuresGraph";
import {
  TRUTH_BAR_TONE,
  buildDomainLandscape,
  directDependencyRoles,
  humanizeTruthReason,
  truthSegmentWidths,
  type DomainLandscapeGroup,
} from "../../featureStatusVisual";
import { Card, FOCUS_RING, cx, tr, useLocale } from "../ui";

export interface ActiveSpineViewProps {
  mission: FeatureMission;
  model: ActiveSpineModel;
  selectedNodeId: string | null;
  relationIndex?: RelationIndex;
  truthFilter?: FeatureTruthKind | null;
  onSelectTruthFilter?: (next: FeatureTruthKind | null) => void;
  onSelectFeature: (featureId: string) => void;
  onResetFocus: () => void;
  onOpenSession: (sessionId: string) => void;
}

function signalTone(signal: SpineWorkSignal): string {
  switch (signal.kind) {
    case "blocked":
      return "bg-fail-tint text-destructive";
    case "active_owner":
    case "active_tasks":
      return "bg-info-tint text-info";
    case "unowned":
      return "bg-wait-tint text-warning";
    case "recent_owner":
    case "idle":
      return "bg-muted text-muted-foreground";
  }
}

/** Visual domain landscape + three-column dependency trace (prerequisites -> focus/active -> unlocks). */
export function ActiveSpineView({
  mission,
  model,
  selectedNodeId,
  relationIndex,
  truthFilter = null,
  onSelectTruthFilter,
  onSelectFeature,
  onResetFocus,
  onOpenSession,
}: ActiveSpineViewProps) {
  const { locale } = useLocale();
  const [landscapeOpen, setLandscapeOpen] = useState(true);
  const featuresById = useMemo(
    () => new Map(mission.features.map((feature) => [feature.id, feature])),
    [mission.features],
  );
  const resolvedRelations = useMemo(
    () => relationIndex ?? buildRelationIndex(mission.features),
    [relationIndex, mission.features],
  );
  const landscapeGroups = useMemo(() => buildDomainLandscape(mission), [mission]);
  const depRoles = useMemo(
    () => directDependencyRoles(selectedNodeId, resolvedRelations),
    [selectedNodeId, resolvedRelations],
  );
  const focused = model.kind === "focused" ? (model.spine[0]?.feature ?? null) : null;

  const spineNodes = useMemo(() => {
    if (focused || truthFilter === null) return model.spine;
    const byId = new Map(model.spine.map((item) => [item.feature.id, item]));
    const matching = mission.features.filter(
      (f) => f.single_truth.kind === truthFilter && f.kind !== "domain",
    );
    const list =
      matching.length > 0
        ? matching
        : mission.features.filter((f) => f.single_truth.kind === truthFilter);
    return list.map<ActiveSpineNode>((f) => {
      const existing = byId.get(f.id);
      if (existing) return existing;
      return {
        feature: f,
        role: f.single_truth.kind === "live" ? "live_reference" : "non_live",
        workSignal: { kind: "idle" },
        sessionId: null,
        directUpstreamCount: resolvedRelations.outgoing[f.id]?.filter((r) => r.kind === "depends_on").length ?? 0,
        directDownstreamCount: resolvedRelations.incoming[f.id]?.filter((r) => r.kind === "depends_on").length ?? 0,
      };
    });
  }, [focused, truthFilter, model.spine, mission.features, resolvedRelations]);

  return (
    <div className="flex flex-col gap-3 xl:min-h-0 xl:min-w-0 xl:flex-1">
      {landscapeGroups.length > 0 && (
        <CapabilityLandscape
          groups={landscapeGroups}
          totalAll={mission.features.length}
          selectedNodeId={selectedNodeId}
          upstreamIds={depRoles.upstreamIds}
          downstreamIds={depRoles.downstreamIds}
          truthFilter={truthFilter}
          open={landscapeOpen}
          locale={locale}
          onToggleOpen={() => setLandscapeOpen((prev) => !prev)}
          onSelectFeature={(id) => (selectedNodeId === id ? onResetFocus() : onSelectFeature(id))}
          onClearFilter={onSelectTruthFilter ? () => onSelectTruthFilter(null) : undefined}
        />
      )}

      {focused && (
        <Card className="shrink-0 px-3 py-1.5">
          <div data-spine-focus-bar="true" className="flex min-w-0 items-center gap-2">
          <Crosshair size={13} aria-hidden="true" className="shrink-0 text-info" />
          <p className="min-w-0 flex-1 truncate text-caption text-foreground">
            <span className="text-muted-foreground">{tr(locale, "已聚焦：", "Focused: ")}</span>
            <span className="font-medium">{featureTitle(focused, locale)}</span>
          </p>
          <button
            type="button"
            onClick={onResetFocus}
            className={cx(
              "inline-flex shrink-0 items-center gap-1 rounded-chip bg-info-tint px-2 py-0.5 text-caption font-medium text-info hover:bg-surface-hover",
              FOCUS_RING,
            )}
          >
            <RotateCcw size={11} aria-hidden="true" />
            {tr(locale, "重置聚焦", "Reset focus")}
          </button>
          </div>
        </Card>
      )}

      <div className="grid grid-cols-1 gap-3 xl:min-h-0 xl:flex-1 xl:grid-cols-3 xl:grid-rows-[minmax(0,1fr)]">
        <ColumnShell
          icon={<ArrowLeft size={14} className="text-info" />}
          title={tr(locale, "前置依赖", "Prerequisites")}
          hint={tr(locale, "需先具备的能力", "What must exist first")}
          count={model.upstream.length}
          emptyMessage={
            focused
              ? tr(locale, "没有前置依赖。", "No prerequisites.")
              : tr(locale, "点击上方能力拼图或中间卡片，透视其前置依赖。", "Select any capability above to trace its prerequisites.")
          }
          highlighted={false}
        >
          {model.upstream.map((item) => (
            <DependencyCard
              key={item.feature.id}
              missionId={mission.id}
              item={item}
              featuresById={featuresById}
              locale={locale}
              selected={selectedNodeId === item.feature.id}
              onSelect={() => onSelectFeature(item.feature.id)}
              onOpenSession={onOpenSession}
            />
          ))}
        </ColumnShell>

        <ColumnShell
          icon={<GitBranch size={14} className="text-info" />}
          title={
            focused
              ? tr(locale, "聚焦", "Focus")
              : truthFilter !== null
                ? tr(locale, `当前推进 · ${featureTruthLabel(truthFilter, locale)}`, `Active · ${featureTruthLabel(truthFilter, locale)}`)
                : tr(locale, "当前推进", "Active")
          }
          hint={
            focused
              ? tr(locale, "你选中的能力", "The capability you picked")
              : tr(locale, "尚未上线、正在推进的能力", "Not live yet and in flight")
          }
          count={spineNodes.length}
          emptyMessage={
            model.kind === "empty"
              ? tr(locale, "该任务还没有定义能力。", "This mission defines no capabilities yet.")
              : truthFilter !== null
                ? tr(locale, "当前筛选状态下暂无能力。", "No capabilities match this filter.")
                : tr(locale, "没有正在推进的能力。", "Nothing in flight.")
          }
          highlighted
        >
          {spineNodes.map((item) => (
            <SpineCard
              key={item.feature.id}
              missionId={mission.id}
              item={item}
              locale={locale}
              selected={selectedNodeId === item.feature.id}
              onSelect={() => onSelectFeature(item.feature.id)}
              onOpenSession={onOpenSession}
            />
          ))}
        </ColumnShell>

        <ColumnShell
          icon={<ArrowRight size={14} className="text-success" />}
          title={tr(locale, "解锁后继", "Unlocks")}
          hint={tr(locale, "完成后可推进的能力", "What it unlocks when done")}
          count={model.downstream.length}
          emptyMessage={
            focused
              ? tr(locale, "没有等待它的后继能力。", "Nothing waits on it.")
              : tr(locale, "选中任一能力，可查看它会解锁的下游能力。", "Select a capability to see what downstream items it unlocks.")
          }
          highlighted={false}
        >
          {model.downstream.map((item) => (
            <DependencyCard
              key={item.feature.id}
              missionId={mission.id}
              item={item}
              featuresById={featuresById}
              locale={locale}
              selected={selectedNodeId === item.feature.id}
              onSelect={() => onSelectFeature(item.feature.id)}
              onOpenSession={onOpenSession}
            />
          ))}
        </ColumnShell>
      </div>
    </div>
  );
}

function ColumnShell({
  icon,
  title,
  hint,
  count,
  emptyMessage,
  highlighted,
  children,
}: {
  icon: React.ReactNode;
  title: string;
  hint: string;
  count: number;
  emptyMessage: string;
  highlighted: boolean;
  children: React.ReactNode;
}) {
  return (
    <section
      aria-label={title}
      className={cx(
        "flex min-h-[240px] min-w-0 flex-col rounded-card bg-surface shadow-card xl:min-h-0 xl:overflow-hidden",
        highlighted ? "border-2 border-info/40" : "border border-surface-border",
      )}
    >
      <header
        title={hint}
        className={cx(
          "flex shrink-0 items-center gap-2 border-b border-surface-border px-3.5 py-2.5",
          highlighted ? "bg-surface-selected" : "bg-surface",
        )}
      >
        {icon}
        <h2 className="min-w-0 truncate text-label font-semibold text-foreground">{title}</h2>
        <span
          className={cx(
            "tnum ml-auto shrink-0 rounded-chip px-1.5 py-px text-micro font-medium",
            highlighted ? "bg-info-tint text-info" : "bg-muted text-muted-foreground",
          )}
        >
          {count}
        </span>
      </header>
      <div className="flex flex-col gap-2 p-2.5 xl:min-h-0 xl:flex-1 xl:overflow-y-auto">
        {count === 0 ? (
          <p className="rounded-control border border-dashed border-surface-border px-3 py-5 text-center text-caption text-faint-foreground">
            {emptyMessage}
          </p>
        ) : (
          children
        )}
      </div>
    </section>
  );
}

function StateBadge({ feature, locale }: { feature: Feature; locale: FeatureLocale }) {
  const truth = feature.single_truth;
  const info = TRUTH_INFO[truth.kind];
  return (
    <span
      data-single-truth={truth.kind}
      title={featureTruthDetail(truth, locale)}
      className={cx(
        "inline-flex shrink-0 items-center gap-1 rounded-chip px-1.5 py-px text-micro font-medium ring-1 ring-inset",
        info.badge,
      )}
    >
      {truth.kind === "unverified_live_drift" ? (
        <ShieldAlert size={10} aria-hidden="true" />
      ) : truth.kind === "verified" || truth.kind === "live" ? (
        <ShieldCheck size={10} aria-hidden="true" />
      ) : (
        <span className={cx("size-1.5 rounded-full", info.dot)} />
      )}
      {featureTruthLabel(truth.kind, locale)}
    </span>
  );
}

function CardTitle({
  feature,
  locale,
  weight,
}: {
  feature: Feature;
  locale: FeatureLocale;
  weight: "font-semibold" | "font-medium";
}) {
  const title = featureTitle(feature, locale);
  const summary = featureSummary(feature, locale);
  return (
    <div className="flex w-full min-w-0 flex-col gap-0.5">
      <h3
        className={cx("text-body leading-snug text-foreground", weight)}
        title={title === feature.title ? undefined : feature.title}
      >
        {title}
      </h3>
      {summary && (
        <p className="line-clamp-2 w-full text-caption text-muted-foreground">{summary}</p>
      )}
    </div>
  );
}

/** What is happening on a card's capability; nothing when it is idle. */
function WorkSignal({ signal, locale }: { signal: SpineWorkSignal; locale: FeatureLocale }) {
  if (signal.kind === "idle") return null;
  return (
    <span className={cx("max-w-full truncate rounded-chip px-1.5 py-px text-micro", signalTone(signal))}>
      {spineWorkSignalText(signal, locale)}
    </span>
  );
}

function SessionButton({
  sessionId,
  locale,
  onOpenSession,
}: {
  sessionId: string;
  locale: FeatureLocale;
  onOpenSession: (sessionId: string) => void;
}) {
  return (
    <button
      type="button"
      onClick={() => onOpenSession(sessionId)}
      className={cx(
        "inline-flex shrink-0 items-center gap-0.5 rounded-chip bg-surface-selected px-1.5 py-px text-micro text-info hover:underline",
        FOCUS_RING,
      )}
    >
      {tr(locale, "会话", "Session")} <ArrowUpRight size={10} aria-hidden="true" />
    </button>
  );
}

function SpineCard({
  missionId,
  item,
  locale,
  selected,
  onSelect,
  onOpenSession,
}: {
  missionId: number;
  item: ActiveSpineNode;
  locale: FeatureLocale;
  selected: boolean;
  onSelect: () => void;
  onOpenSession: (sessionId: string) => void;
}) {
  const { feature } = item;
  return (
    <article
      className={cx(
        "flex w-full flex-col gap-2 rounded-control border p-3 transition-colors",
        selected ? "border-info bg-surface-selected" : "border-surface-border bg-surface",
      )}
    >
      <button
        type="button"
        onClick={onSelect}
        aria-pressed={selected}
        className={cx(
          "flex w-full flex-col gap-1.5 rounded-control text-left transition-colors hover:bg-surface-hover",
          FOCUS_RING,
        )}
      >
        <div className="flex w-full flex-wrap items-center gap-1.5">
          <StateBadge feature={feature} locale={locale} />
          {feature.objectives.length > 0 && (
            <span className="tnum ml-auto font-mono text-micro text-faint-foreground">
              {objectiveName(missionId, feature.objectives[0])}
            </span>
          )}
        </div>
        <CardTitle feature={feature} locale={locale} weight="font-semibold" />
      </button>
      {(item.workSignal.kind !== "idle" || item.sessionId) ? (
        <div className="flex flex-wrap items-center gap-1.5">
          <WorkSignal signal={item.workSignal} locale={locale} />
          {item.sessionId && (
            <span className="ml-auto">
              <SessionButton sessionId={item.sessionId} locale={locale} onOpenSession={onOpenSession} />
            </span>
          )}
        </div>
      ) : (
        <SpineTruthFooter item={item} locale={locale} />
      )}
    </article>
  );
}

function SpineTruthFooter({ item, locale }: { item: ActiveSpineNode; locale: FeatureLocale }) {
  const { feature } = item;
  const st = feature.single_truth;
  let note: string | null = null;
  let tone = "text-faint-foreground";
  if (st.kind === "unverified_live_drift") {
    note = humanizeTruthReason(st.reason, locale);
    tone = "text-destructive";
  } else if (st.kind === "unproven") {
    note = humanizeTruthReason(st.reason, locale);
    tone = "text-muted-foreground";
  } else if (st.kind === "verified") {
    note = tr(locale, `已验基线 ${st.commit.slice(0, 8)}，待部署锚定`, `Verified ${st.commit.slice(0, 8)}, awaiting deploy anchor`);
    tone = "text-info";
  } else if (st.kind === "live") {
    note = tr(locale, `已锚定部署 #${st.deploy_event} (${st.commit.slice(0, 8)})`, `Live deploy #${st.deploy_event} (${st.commit.slice(0, 8)})`);
    tone = "text-success";
  }

  const hasLinks = item.directUpstreamCount > 0 || item.directDownstreamCount > 0;
  if (!note && !hasLinks && feature.files.length === 0) return null;

  return (
    <div className="flex flex-wrap items-center gap-x-2.5 gap-y-1 border-t border-surface-border/60 pt-1.5 text-micro">
      {note && <span className={cx("min-w-0 flex-1 truncate", tone)} title={note}>{note}</span>}
      {(hasLinks || feature.files.length > 0) && (
        <span className="tnum ml-auto shrink-0 text-faint-foreground">
          {item.directUpstreamCount > 0 ? tr(locale, `前置 ${item.directUpstreamCount}`, `←${item.directUpstreamCount}`) : ""}
          {item.directUpstreamCount > 0 && item.directDownstreamCount > 0 ? " · " : ""}
          {item.directDownstreamCount > 0 ? tr(locale, `解锁 ${item.directDownstreamCount}`, `→${item.directDownstreamCount}`) : ""}
          {hasLinks && feature.files.length > 0 ? " · " : ""}
          {feature.files.length > 0 ? tr(locale, `${feature.files.length} 文件`, `${feature.files.length}f`) : ""}
        </span>
      )}
    </div>
  );
}

function CapabilityLandscape({
  groups,
  totalAll,
  selectedNodeId,
  upstreamIds,
  downstreamIds,
  truthFilter,
  open,
  locale,
  onToggleOpen,
  onSelectFeature,
  onClearFilter,
}: {
  groups: ReadonlyArray<DomainLandscapeGroup>;
  totalAll: number;
  selectedNodeId: string | null;
  upstreamIds: ReadonlySet<string>;
  downstreamIds: ReadonlySet<string>;
  truthFilter: FeatureTruthKind | null;
  open: boolean;
  locale: FeatureLocale;
  onToggleOpen: () => void;
  onSelectFeature: (id: string) => void;
  onClearFilter?: () => void;
}) {
  const totalCaps = groups.reduce((sum, g) => sum + g.total, 0);
  const countText =
    totalCaps < totalAll
      ? tr(
          locale,
          `${groups.length} 个领域组 · ${totalCaps} 项子能力（共 ${totalAll} 项）`,
          `${groups.length} groups · ${totalCaps} capabilities (${totalAll} total)`,
        )
      : tr(locale, `${groups.length} 个领域 · ${totalCaps} 项能力`, `${groups.length} domains · ${totalCaps} items`);
  return (
    <Card className="shrink-0 px-3 py-2">
      <div data-capability-landscape="true" className="flex flex-col gap-2">
        <div className="flex min-w-0 flex-wrap items-center gap-x-2.5 gap-y-1">
          <div className="flex items-center gap-1.5 text-label font-semibold text-foreground">
            <LayoutGrid size={13} className="shrink-0 text-info" aria-hidden="true" />
            <span>{tr(locale, "能力现状全景", "Capability Landscape")}</span>
          </div>
          <span className="tnum text-micro text-muted-foreground">{countText}</span>
          {selectedNodeId ? (
            <span className="flex flex-wrap items-center gap-1.5 text-micro text-muted-foreground">
              <span className="inline-flex items-center gap-1 rounded-chip bg-info-tint px-1.5 py-px text-info">
                {tr(locale, `前置 ${upstreamIds.size}`, `${upstreamIds.size} upstream`)}
              </span>
              <span className="inline-flex items-center gap-1 rounded-chip bg-ok-tint px-1.5 py-px text-success">
                {tr(locale, `后继 ${downstreamIds.size}`, `${downstreamIds.size} downstream`)}
              </span>
            </span>
          ) : (
            <span className="hidden text-micro text-faint-foreground sm:inline">
              {tr(locale, "点击任意能力拼图即可查看详情与上下游依赖链", "Click any capability tile to inspect details and dependency chain")}
            </span>
          )}
          <div className="ml-auto flex items-center gap-1.5">
            {truthFilter !== null && onClearFilter && (
              <button
                type="button"
                onClick={onClearFilter}
                className={cx(
                  "rounded-chip bg-surface-selected px-1.5 py-0.5 text-micro font-medium text-foreground hover:bg-surface-hover",
                  FOCUS_RING,
                )}
              >
                {tr(locale, `筛选：${featureTruthLabel(truthFilter, locale)} ×`, `Filter: ${featureTruthLabel(truthFilter, locale)} ×`)}
              </button>
            )}
            <button
              type="button"
              onClick={onToggleOpen}
              aria-expanded={open}
              className={cx(
                "inline-flex items-center gap-1 rounded-chip bg-muted px-2 py-0.5 text-micro font-medium text-muted-foreground hover:bg-surface-hover hover:text-foreground",
                FOCUS_RING,
              )}
            >
              {open ? <ChevronUp size={12} aria-hidden="true" /> : <ChevronDown size={12} aria-hidden="true" />}
              {open ? tr(locale, "收起全景", "Collapse") : tr(locale, "展开全景", "Expand")}
            </button>
          </div>
        </div>

        {open && (
          <div
            className={cx(
              "grid grid-cols-1 gap-2 sm:grid-cols-2 xl:max-h-[42vh] xl:overflow-y-auto xl:pr-0.5",
              selectedNodeId ? "xl:grid-cols-3" : "lg:grid-cols-4 xl:grid-cols-5",
            )}
          >
            {groups.map((group) => (
              <LandscapeDomainTile
                key={group.id}
                group={group}
                selectedNodeId={selectedNodeId}
                upstreamIds={upstreamIds}
                downstreamIds={downstreamIds}
                truthFilter={truthFilter}
                locale={locale}
                onSelectFeature={onSelectFeature}
              />
            ))}
          </div>
        )}
      </div>
    </Card>
  );
}

function LandscapeDomainTile({
  group,
  selectedNodeId,
  upstreamIds,
  downstreamIds,
  truthFilter,
  locale,
  onSelectFeature,
}: {
  group: DomainLandscapeGroup;
  selectedNodeId: string | null;
  upstreamIds: ReadonlySet<string>;
  downstreamIds: ReadonlySet<string>;
  truthFilter: FeatureTruthKind | null;
  locale: FeatureLocale;
  onSelectFeature: (id: string) => void;
}) {
  const title = locale === "zh" ? group.titleZh : group.titleEn;
  const segments = truthSegmentWidths(group.counts);
  const ratioLabel =
    group.counts.live > 0
      ? tr(locale, `上线 ${group.counts.live}/${group.total}`, `${group.counts.live}/${group.total} live`)
      : group.counts.verified > 0
        ? tr(locale, `已验 ${group.counts.verified}/${group.total}`, `${group.counts.verified}/${group.total} ver`)
        : group.counts.undefined === group.total
          ? tr(locale, `${group.total} 项`, `${group.total}`)
          : tr(locale, `0/${group.total} 已验`, `0/${group.total}`);
  const ratioTone =
    group.counts.unverified_live_drift > 0 || group.blockedCount > 0
      ? "text-destructive"
      : group.counts.live > 0
        ? "text-success"
        : group.counts.verified > 0
          ? "text-info"
          : "text-muted-foreground";

  return (
    <section
      data-landscape-domain={group.id}
      aria-label={title}
      className="flex min-w-0 flex-col gap-1.5 rounded-control border border-surface-border bg-page-canvas/70 p-2"
    >
      <div className="flex min-w-0 items-center gap-1.5">
        <h3 className="min-w-0 flex-1 truncate text-caption font-semibold text-foreground" title={title}>
          {title}
        </h3>
        <span className={cx("tnum shrink-0 text-micro font-medium", ratioTone)}>
          {ratioLabel}
        </span>
      </div>
      <div aria-hidden="true" className="flex h-1 w-full overflow-hidden rounded-full bg-inset">
        {segments.map((seg) => (
          <div
            key={seg.kind}
            style={{ width: `${seg.pct}%` }}
            className={cx("h-full min-w-[3px]", TRUTH_BAR_TONE[seg.kind])}
          />
        ))}
      </div>
      <div
        className={cx(
          "gap-1",
          group.features.length > 4 ? "grid grid-cols-2" : "flex flex-col",
        )}
      >
        {group.features.map((cap) => {
          const truthKind = cap.single_truth.kind;
          const capTitle = featureTitle(cap, locale);
          const isSelected = selectedNodeId === cap.id;
          const isUp = upstreamIds.has(cap.id);
          const isDown = downstreamIds.has(cap.id);
          const matchesFilter = truthFilter === null || truthKind === truthFilter;
          const dimmed =
            (!matchesFilter && !isSelected) ||
            (selectedNodeId !== null && !isSelected && !isUp && !isDown && matchesFilter);

          const roleTone = isSelected
            ? "bg-surface-selected text-foreground ring-2 ring-info font-semibold"
            : isUp
              ? "bg-info-tint text-info ring-1 ring-info/60 font-medium"
              : isDown
                ? "bg-ok-tint text-success ring-1 ring-success/60 font-medium"
                : TRUTH_INFO[truthKind].badge;

          const reasonText =
            cap.single_truth.kind === "unproven" || cap.single_truth.kind === "unverified_live_drift"
              ? ` · ${humanizeTruthReason(cap.single_truth.reason, locale)}`
              : "";
          const capId = cap.id;

          return (
            <button
              key={capId}
              type="button"
              data-landscape-cap={capId}
              data-single-truth={truthKind}
              aria-pressed={isSelected}
              onClick={() => onSelectFeature(capId)}
              title={`${capTitle} [${featureTruthLabel(truthKind, locale)}]${reasonText}`}
              className={cx(
                "inline-flex w-full min-w-0 items-center gap-1 rounded-chip px-1.5 py-0.5 text-left text-micro transition-opacity ring-1 ring-inset",
                roleTone,
                dimmed && "opacity-35 hover:opacity-85",
                !dimmed && "hover:opacity-90",
                FOCUS_RING,
              )}
            >
              <span className={cx("size-1.5 shrink-0 rounded-full", TRUTH_INFO[truthKind].dot)} />
              <span className="min-w-0 flex-1 truncate">{capTitle}</span>
            </button>
          );
        })}
      </div>
    </section>
  );
}

function DependencyCard({
  missionId,
  item,
  featuresById,
  locale,
  selected,
  onSelect,
  onOpenSession,
}: {
  missionId: number;
  item: SpineDependencyNode;
  featuresById: ReadonlyMap<string, Feature>;
  locale: FeatureLocale;
  selected: boolean;
  onSelect: () => void;
  onOpenSession: (sessionId: string) => void;
}) {
  const { feature } = item;
  return (
    <article
      className={cx(
        "flex w-full flex-col gap-2 rounded-control border p-2.5 transition-colors",
        selected ? "border-info bg-surface-selected" : "border-surface-border bg-surface",
      )}
    >
      <button
        type="button"
        onClick={onSelect}
        aria-pressed={selected}
        className={cx(
          "flex w-full flex-col gap-1.5 rounded-control text-left transition-colors hover:bg-surface-hover",
          FOCUS_RING,
        )}
      >
        <div className="flex w-full flex-wrap items-center gap-1.5">
          <StateBadge feature={feature} locale={locale} />
          {item.proximity !== "direct" && item.depth >= 2 && (
            <span className="tnum rounded-chip bg-muted px-1.5 py-px text-micro text-muted-foreground">
              {tr(locale, `间接 ${item.depth} 跳`, `${item.depth} hops`)}
            </span>
          )}
          {feature.objectives.length > 0 && (
            <span className="tnum ml-auto font-mono text-micro text-faint-foreground">
              {objectiveName(missionId, feature.objectives[0])}
            </span>
          )}
        </div>

        <CardTitle feature={feature} locale={locale} weight="font-medium" />

        {item.links.length > 0 && (
          <div className="flex w-full min-w-0 flex-wrap gap-1">
            {item.links.slice(0, 3).map((link) => {
              const words = spineLinkText(link, featuresById, locale);
              return (
                <span
                  key={`${link.viaFeatureId}:${link.edgeKind}`}
                  title={words.title}
                  data-spine-link="true"
                  className="max-w-full truncate rounded-chip bg-muted px-1.5 py-px text-micro text-muted-foreground"
                >
                  <span className="font-medium text-foreground">{words.relation}</span>
                  {" · "}
                  {words.target}
                </span>
              );
            })}
          </div>
        )}
      </button>

      {(item.workSignal.kind !== "idle" || item.sessionId) && (
        <div className="flex flex-wrap items-center gap-1.5">
          <WorkSignal signal={item.workSignal} locale={locale} />
          {item.sessionId && (
            <span className="ml-auto">
              <SessionButton sessionId={item.sessionId} locale={locale} onOpenSession={onOpenSession} />
            </span>
          )}
        </div>
      )}
    </article>
  );
}
