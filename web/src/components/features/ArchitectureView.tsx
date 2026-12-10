import {
  ArrowDown,
  ArrowRight,
  ArrowUp,
  ChevronDown,
  ChevronUp,
  Layers,
  Network,
  OctagonAlert,
  RotateCcw,
  ShieldAlert,
} from "lucide-react";
import { Fragment, useEffect, useMemo, useState } from "react";

import type {
  ArchitectureEntityCard,
  ArchitectureModel,
  EntityRelationRole,
} from "../../architectureModel";
import { entityRelationRole } from "../../architectureModel";
import type { FeatureLocale } from "../../features";
import { TRUTH_INFO, featureSummary, featureTitle, featureTruthDetail, featureTruthLabel } from "../../features";
import { TRUTH_BAR_TONE, truthSegmentWidths } from "../../featureStatusVisual";
import { Card, FOCUS_RING, cx, tr, useLocale } from "../ui";

export interface ArchitectureViewProps {
  model: ArchitectureModel;
  selectedNodeId: string | null;
  onSelectFeature: (featureId: string) => void;
  onJumpToMindMap: (featureId: string) => void;
}

const SUB_CAP_PREVIEW_LIMIT = 4;

/** Layered architecture overview mapping Spawn's real entities, core
 * responsibilities, explicit boundaries, live capability rollups, and
 * clean entity-level upstream/downstream highlighting. */
export function ArchitectureView({
  model,
  selectedNodeId,
  onSelectFeature,
  onJumpToMindMap,
}: ArchitectureViewProps) {
  const { locale } = useLocale();
  const [focusedEntityId, setFocusedEntityId] = useState<string | null>(null);
  const [expandedCards, setExpandedCards] = useState<Set<string>>(() => new Set());

  useEffect(() => {
    if (focusedEntityId && !model.entityById[focusedEntityId]) {
      setFocusedEntityId(null);
    }
  }, [focusedEntityId, model.entityById]);

  const focusedEntity = focusedEntityId ? (model.entityById[focusedEntityId] ?? null) : null;
  const totalEntities = useMemo(
    () => model.layers.reduce((sum, layer) => sum + layer.entities.length, 0),
    [model.layers],
  );
  const flowLayers = useMemo(() => {
    const runtime = model.layers.filter((layer) => layer.id !== "foundation");
    return runtime.map((layer) => {
      const counts = { undefined: 0, unproven: 0, verified: 0, live: 0, unverified_live_drift: 0 };
      let total = 0;
      for (const entity of layer.entities) {
        total += entity.totalFeatures;
        counts.undefined += entity.truthCounts.undefined;
        counts.unproven += entity.truthCounts.unproven;
        counts.verified += entity.truthCounts.verified;
        counts.live += entity.truthCounts.live;
        counts.unverified_live_drift += entity.truthCounts.unverified_live_drift;
      }
      return {
        id: layer.id,
        title: locale === "zh" ? layer.titleZh : layer.titleEn,
        counts,
        total,
        segments: truthSegmentWidths(counts),
      };
    });
  }, [model.layers, locale]);

  const toggleExpandCard = (entityId: string) => {
    setExpandedCards((prev) => {
      const next = new Set(prev);
      if (next.has(entityId)) next.delete(entityId);
      else next.add(entityId);
      return next;
    });
  };

  const toggleFocusEntity = (entityId: string) => {
    setFocusedEntityId((prev) => (prev === entityId ? null : entityId));
  };

  if (model.layers.length === 0) {
    return (
      <div
        data-architecture-view="true"
        className="grid flex-1 place-items-center rounded-card border border-surface-border bg-surface p-8 text-center text-label text-muted-foreground"
      >
        {tr(locale, "当前任务暂无可展示的架构实体。", "No architecture entities available for this mission.")}
      </div>
    );
  }

  return (
    <div data-architecture-view="true" className="flex min-w-0 flex-1 flex-col gap-3">
      {/* Architecture summary & dependency focus bar */}
      <Card className="shrink-0 px-3.5 py-2.5">
        <div className="flex min-w-0 flex-wrap items-center gap-x-3 gap-y-2">
          <div className="flex min-w-0 items-center gap-2 text-label font-semibold text-foreground">
            <Layers size={14} className="shrink-0 text-info" aria-hidden="true" />
            <span>
              {model.mode === "canonical"
                ? tr(locale, "系统架构实体与职责边界", "System Architecture Entities & Responsibilities")
                : tr(locale, "领域实体与职责分布", "Domain Entities & Responsibilities")}
            </span>
          </div>

          <div className="flex flex-wrap items-center gap-1.5 text-micro text-muted-foreground">
            {model.mode === "canonical" ? (
              <>
                <span className="tnum rounded-chip bg-muted px-2 py-0.5">
                  {tr(locale, `${model.runtimeLayerCount} 个运行层`, `${model.runtimeLayerCount} layers`)}
                </span>
                <span className="tnum rounded-chip bg-muted px-2 py-0.5">
                  {tr(locale, `${model.runtimeEntityCount} 个核心实体`, `${model.runtimeEntityCount} runtime entities`)}
                </span>
                {model.foundationEntityCount > 0 && (
                  <span className="tnum rounded-chip bg-muted px-2 py-0.5">
                    {tr(locale, `另含 ${model.foundationEntityCount} 组工程底座`, `+${model.foundationEntityCount} foundation`)}
                  </span>
                )}
              </>
            ) : (
              <span className="tnum rounded-chip bg-muted px-2 py-0.5">
                {tr(locale, `${totalEntities} 个领域实体`, `${totalEntities} entities`)}
              </span>
            )}
            <span className="tnum rounded-chip bg-muted px-2 py-0.5">
              {tr(locale, `${model.totalMappedFeatures} 项子能力`, `${model.totalMappedFeatures} capabilities`)}
            </span>
            {model.totalFiles > 0 && (
              <span className="tnum rounded-chip bg-muted px-2 py-0.5">
                {tr(locale, `${model.totalFiles} 个代码文件`, `${model.totalFiles} files`)}
              </span>
            )}
          </div>

          <span className="ml-auto text-caption text-faint-foreground">
            {tr(
              locale,
              "点击实体高亮上下游依赖，点击子能力查看详情或定位导图",
              "Click an entity to trace upstream/downstream boundaries, or inspect any capability",
            )}
          </span>
        </div>

        {flowLayers.length > 1 && (
          <div
            data-architecture-flow-strip="true"
            className="mt-2.5 flex min-w-0 flex-wrap items-center gap-1.5 border-t border-surface-border pt-2"
          >
            {flowLayers.map((layer, index) => (
              <Fragment key={layer.id}>
                {index > 0 && (
                  <ArrowRight size={11} className="shrink-0 text-faint-foreground" aria-hidden="true" />
                )}
                <button
                  type="button"
                  onClick={() =>
                    document
                      .querySelector(`[data-architecture-layer="${layer.id}"]`)
                      ?.scrollIntoView({ behavior: "smooth", block: "start" })
                  }
                  className={cx(
                    "flex min-w-0 items-center gap-2 rounded-control border border-surface-border bg-page-canvas/70 px-2 py-1 text-left text-micro hover:border-line-strong hover:bg-surface-hover",
                    FOCUS_RING,
                  )}
                >
                  <span className="truncate font-medium text-foreground">{layer.title}</span>
                  <span className="flex h-1.5 w-10 shrink-0 overflow-hidden rounded-full bg-inset">
                    {layer.segments.map((seg) => (
                      <span
                        key={seg.kind}
                        style={{ width: `${seg.pct}%` }}
                        className={cx("h-full min-w-[2px]", TRUTH_BAR_TONE[seg.kind])}
                      />
                    ))}
                  </span>
                  <span className="tnum shrink-0 text-faint-foreground">
                    {layer.counts.live > 0
                      ? `${layer.counts.live}/${layer.total}`
                      : layer.counts.verified > 0
                        ? `${layer.counts.verified}/${layer.total}`
                        : layer.total}
                  </span>
                </button>
              </Fragment>
            ))}
          </div>
        )}

        {focusedEntity && (
          <div
            data-architecture-focus-bar="true"
            className="mt-2.5 flex min-w-0 flex-wrap items-center gap-2 border-t border-surface-border pt-2 text-caption"
          >
            <span className="rounded-chip bg-surface-selected px-2 py-0.5 font-semibold text-foreground">
              {entityTitle(focusedEntity, locale)}
            </span>

            {focusedEntity.upstreamEntityIds.length > 0 && (
              <div className="flex flex-wrap items-center gap-1">
                <span className="inline-flex items-center gap-0.5 text-micro font-medium text-info">
                  <ArrowUp size={11} aria-hidden="true" />
                  {tr(locale, "上游依赖：", "Depends on:")}
                </span>
                {focusedEntity.upstreamEntityIds.map((upId) => {
                  const target = model.entityById[upId];
                  if (!target) return null;
                  return (
                    <button
                      key={upId}
                      type="button"
                      onClick={() => setFocusedEntityId(upId)}
                      className={cx(
                        "rounded-chip bg-info-tint px-1.5 py-0.5 text-micro font-medium text-info hover:underline",
                        FOCUS_RING,
                      )}
                    >
                      {entityTitle(target, locale)}
                    </button>
                  );
                })}
              </div>
            )}

            {focusedEntity.downstreamEntityIds.length > 0 && (
              <div className="flex flex-wrap items-center gap-1">
                <span className="inline-flex items-center gap-0.5 text-micro font-medium text-success">
                  <ArrowDown size={11} aria-hidden="true" />
                  {tr(locale, "服务下游：", "Serves:")}
                </span>
                {focusedEntity.downstreamEntityIds.map((downId) => {
                  const target = model.entityById[downId];
                  if (!target) return null;
                  return (
                    <button
                      key={downId}
                      type="button"
                      onClick={() => setFocusedEntityId(downId)}
                      className={cx(
                        "rounded-chip bg-ok-tint px-1.5 py-0.5 text-micro font-medium text-success hover:underline",
                        FOCUS_RING,
                      )}
                    >
                      {entityTitle(target, locale)}
                    </button>
                  );
                })}
              </div>
            )}

            <button
              type="button"
              onClick={() => setFocusedEntityId(null)}
              className={cx(
                "ml-auto inline-flex shrink-0 items-center gap-1 rounded-chip bg-muted px-2 py-0.5 text-micro font-medium text-muted-foreground hover:text-foreground",
                FOCUS_RING,
              )}
            >
              <RotateCcw size={11} aria-hidden="true" />
              {tr(locale, "清除聚焦", "Clear focus")}
            </button>
          </div>
        )}
      </Card>

      {/* Layered swimlanes */}
      <div className="flex flex-col gap-2">
        {model.layers.map((layer, index) => {
          const nextLayer = model.layers[index + 1] ?? null;
          const showHandoff =
            nextLayer !== null &&
            layer.id !== "foundation" &&
            nextLayer.id !== "foundation" &&
            Boolean(layer.flowDownZh || layer.flowUpZh);
          const showFoundationSplit =
            nextLayer !== null && layer.id !== "foundation" && nextLayer.id === "foundation";

          return (
            <Fragment key={layer.id}>
              <section
                aria-label={locale === "zh" ? layer.titleZh : layer.titleEn}
                data-architecture-layer={layer.id}
                className="flex min-w-0 flex-col gap-2.5 rounded-card border border-surface-border bg-inset/70 p-3 sm:p-3.5"
              >
                <header className="flex flex-wrap items-baseline gap-x-2.5 gap-y-1 px-0.5">
                  <h2 className="text-label font-semibold text-foreground">
                    {locale === "zh" ? layer.titleZh : layer.titleEn}
                  </h2>
                  <p className="text-caption text-muted-foreground">
                    {locale === "zh" ? layer.subtitleZh : layer.subtitleEn}
                  </p>
                </header>

                <div
                  className={cx(
                    "grid grid-cols-1 gap-3",
                    layer.entities.length > 1 && "md:grid-cols-2",
                  )}
                >
                  {layer.entities.map((entity) => {
                    const role = entityRelationRole(focusedEntityId, entity.id, model.entityById);
                    return (
                      <EntityCard
                        key={entity.id}
                        entity={entity}
                        role={role}
                        hasFocus={focusedEntityId !== null}
                        expanded={expandedCards.has(entity.id)}
                        selectedNodeId={selectedNodeId}
                        entityById={model.entityById}
                        locale={locale}
                        onToggleFocus={() => toggleFocusEntity(entity.id)}
                        onToggleExpand={() => toggleExpandCard(entity.id)}
                        onSelectFeature={onSelectFeature}
                        onJumpToMindMap={onJumpToMindMap}
                      />
                    );
                  })}
                </div>
              </section>

              {showHandoff && (
                <div
                  aria-hidden="true"
                  className="flex flex-wrap items-center justify-center gap-x-4 gap-y-1 py-0.5 text-micro text-muted-foreground"
                >
                  {(locale === "zh" ? layer.flowDownZh : layer.flowDownEn) && (
                    <span className="inline-flex items-center gap-1 rounded-chip border border-surface-border bg-surface px-2.5 py-0.5">
                      <ArrowDown size={11} className="text-info" />
                      {locale === "zh" ? layer.flowDownZh : layer.flowDownEn}
                    </span>
                  )}
                  {(locale === "zh" ? layer.flowUpZh : layer.flowUpEn) && (
                    <span className="inline-flex items-center gap-1 rounded-chip border border-surface-border bg-surface px-2.5 py-0.5">
                      <ArrowUp size={11} className="text-success" />
                      {locale === "zh" ? layer.flowUpZh : layer.flowUpEn}
                    </span>
                  )}
                </div>
              )}

              {showFoundationSplit && (
                <div className="flex items-center gap-3 px-2 py-1 text-micro text-faint-foreground">
                  <div className="h-px flex-1 bg-surface-border" />
                  <span>{tr(locale, "工程支撑与跨层专项", "Engineering Foundation & Initiatives")}</span>
                  <div className="h-px flex-1 bg-surface-border" />
                </div>
              )}
            </Fragment>
          );
        })}
      </div>
    </div>
  );
}

function entityTitle(entity: ArchitectureEntityCard, locale: FeatureLocale): string {
  return locale === "zh" ? entity.titleZh : entity.titleEn;
}

function EntityCard({
  entity,
  role,
  hasFocus,
  expanded,
  selectedNodeId,
  entityById,
  locale,
  onToggleFocus,
  onToggleExpand,
  onSelectFeature,
  onJumpToMindMap,
}: {
  entity: ArchitectureEntityCard;
  role: EntityRelationRole;
  hasFocus: boolean;
  expanded: boolean;
  selectedNodeId: string | null;
  entityById: Readonly<Record<string, ArchitectureEntityCard>>;
  locale: FeatureLocale;
  onToggleFocus: () => void;
  onToggleExpand: () => void;
  onSelectFeature: (featureId: string) => void;
  onJumpToMindMap: (featureId: string) => void;
}) {
  const title = entityTitle(entity, locale);
  const carrier = locale === "zh" ? entity.carrierZh : entity.carrierEn;
  const responsibility = locale === "zh" ? entity.responsibilityZh : entity.responsibilityEn;
  const boundary = locale === "zh" ? entity.boundaryZh : entity.boundaryEn;

  const hasOverflow = entity.features.length > SUB_CAP_PREVIEW_LIMIT;
  const shownFeatures =
    expanded || !hasOverflow
      ? entity.features
      : entity.features.slice(0, SUB_CAP_PREVIEW_LIMIT);
  const hiddenCount = entity.features.length - shownFeatures.length;

  const dimmed = hasFocus && role === "neutral";

  return (
    <article
      data-architecture-entity={entity.id}
      data-entity-role={role}
      className={cx(
        "flex min-w-0 flex-col gap-2.5 rounded-card border bg-surface p-3.5 shadow-card transition-[border-color,box-shadow,opacity]",
        role === "focused"
          ? "border-accent-ink ring-2 ring-accent-ink/25 shadow-raised"
          : role === "upstream"
            ? "border-info shadow-raised"
            : role === "downstream"
              ? "border-success shadow-raised"
              : "border-surface-border hover:border-line-strong",
        dimmed && "opacity-55",
      )}
    >
      {/* Card Header: clickable to focus upstream/downstream boundaries */}
      <button
        type="button"
        onClick={onToggleFocus}
        aria-pressed={role === "focused"}
        className={cx(
          "flex w-full flex-col gap-1.5 rounded-control text-left transition-colors hover:bg-surface-hover/60",
          FOCUS_RING,
        )}
      >
        <div className="flex w-full flex-wrap items-start gap-2">
          <div className="min-w-0 flex-1">
            <div className="flex flex-wrap items-center gap-1.5">
              <h3 className="text-body font-semibold text-foreground">{title}</h3>
              {role === "focused" && (
                <span className="rounded-chip bg-surface-selected px-1.5 py-px text-micro font-medium text-foreground">
                  {tr(locale, "当前聚焦", "Focused")}
                </span>
              )}
              {role === "upstream" && (
                <span className="rounded-chip bg-info-tint px-1.5 py-px text-micro font-medium text-info">
                  {tr(locale, "上游依赖", "Upstream")}
                </span>
              )}
              {role === "downstream" && (
                <span className="rounded-chip bg-ok-tint px-1.5 py-px text-micro font-medium text-success">
                  {tr(locale, "服务下游", "Downstream")}
                </span>
              )}
            </div>
            <p className="mt-0.5 text-micro text-muted-foreground">{carrier}</p>
          </div>

          <div className="flex shrink-0 flex-wrap items-center gap-1.5 text-micro">
            {entity.blockedCount > 0 && (
              <span className="tnum inline-flex items-center gap-0.5 rounded-chip bg-fail-tint px-1.5 py-px font-medium text-destructive">
                <OctagonAlert size={11} aria-hidden="true" />
                {entity.blockedCount}
              </span>
            )}
            {entity.truthCounts.unverified_live_drift > 0 && (
              <span
                data-drift-warning="true"
                className="tnum inline-flex items-center gap-0.5 rounded-chip bg-fail-tint px-1.5 py-px font-medium text-destructive"
              >
                <ShieldAlert size={11} aria-hidden="true" />
                {tr(
                  locale,
                  `${entity.truthCounts.unverified_live_drift} 漂移`,
                  `${entity.truthCounts.unverified_live_drift} drift`,
                )}
              </span>
            )}
            {entity.truthCounts.verified > 0 && (
              <span className="tnum rounded-chip bg-info-tint px-1.5 py-px font-medium text-info">
                {tr(locale, `已验 ${entity.truthCounts.verified}`, `Verified ${entity.truthCounts.verified}`)}
              </span>
            )}
            <span data-truth-count="live" className="tnum rounded-chip bg-ok-tint px-1.5 py-px font-medium text-success">
              {tr(
                locale,
                `已上线 ${entity.truthCounts.live}/${entity.totalFeatures}`,
                `Live ${entity.truthCounts.live}/${entity.totalFeatures}`,
              )}
            </span>
            {entity.totalFiles > 0 && (
              <span className="tnum rounded-chip bg-muted px-1.5 py-px text-muted-foreground">
                {tr(locale, `${entity.totalFiles} 文件`, `${entity.totalFiles} files`)}
              </span>
            )}
          </div>
        </div>

        {/* 5-state closed FeatureTruth proportional progress bar */}
        <div
          aria-hidden="true"
          className="flex h-1.5 w-full overflow-hidden rounded-full bg-inset"
        >
          {truthSegmentWidths(entity.truthCounts).map((seg) => (
            <div key={seg.kind} style={{ width: `${seg.pct}%` }} className={TRUTH_BAR_TONE[seg.kind]} />
          ))}
        </div>
      </button>

      {/* Core Responsibility & Explicit Boundary */}
      <div className="flex flex-col gap-1.5 rounded-control border border-surface-border bg-page-canvas/70 px-2.5 py-2">
        <div className="text-caption leading-snug text-foreground">
          <span className="mr-1.5 inline-block rounded-chip bg-info-tint px-1.5 py-px text-micro font-medium text-info">
            {tr(locale, "职责", "Role")}
          </span>
          {responsibility}
        </div>
        <div className="flex items-start gap-1.5 text-micro leading-snug text-muted-foreground">
          <ShieldAlert size={12} className="mt-0.5 shrink-0 text-faint-foreground" aria-hidden="true" />
          <span>
            <strong className="font-medium text-foreground">
              {tr(locale, "边界：", "Boundary: ")}
            </strong>
            {boundary}
          </span>
        </div>
      </div>

      {/* Compact entity dependency summary (only rendered if entity connects upstream/downstream) */}
      {(entity.upstreamEntityIds.length > 0 || entity.downstreamEntityIds.length > 0) && (
        <div className="flex flex-wrap items-center gap-x-3 gap-y-1 text-micro text-muted-foreground">
          {entity.upstreamEntityIds.length > 0 && (
            <span className="inline-flex flex-wrap items-center gap-1">
              <span className="text-faint-foreground">{tr(locale, "依赖：", "Uses:")}</span>
              <span>
                {entity.upstreamEntityIds
                  .map((id) => entityById[id])
                  .filter(Boolean)
                  .map((target) => entityTitle(target, locale))
                  .join(" · ")}
              </span>
            </span>
          )}
          {entity.downstreamEntityIds.length > 0 && (
            <span className="inline-flex flex-wrap items-center gap-1">
              <ArrowRight size={10} className="text-faint-foreground" aria-hidden="true" />
              <span className="text-faint-foreground">{tr(locale, "供给：", "Feeds:")}</span>
              <span>
                {entity.downstreamEntityIds
                  .map((id) => entityById[id])
                  .filter(Boolean)
                  .map((target) => entityTitle(target, locale))
                  .join(" · ")}
              </span>
            </span>
          )}
        </div>
      )}

      {/* Bound Sub-Capabilities */}
      {entity.features.length > 0 && (
        <div className="flex flex-col gap-1 border-t border-surface-border pt-2">
          <div className="flex items-center justify-between px-0.5 text-micro text-faint-foreground">
            <span>{tr(locale, "包含子能力", "Capabilities")}</span>
            <span className="tnum">
              {tr(locale, `共 ${entity.features.length} 项`, `${entity.features.length} total`)}
            </span>
          </div>
          <ul className="flex flex-col gap-1">
            {shownFeatures.map((feature) => {
              const titleText = featureTitle(feature, locale);
              const summaryText = featureSummary(feature, locale);
              const isSelected = selectedNodeId === feature.id;
              return (
                <li key={feature.id} className="flex min-w-0 items-stretch gap-1">
                  <button
                    type="button"
                    onClick={() => onSelectFeature(feature.id)}
                    aria-pressed={isSelected}
                    className={cx(
                      "flex min-w-0 flex-1 items-start gap-2 rounded-control border px-2 py-1.5 text-left transition-colors",
                      isSelected
                        ? "border-info bg-surface-selected"
                        : "border-transparent bg-page-canvas/50 hover:border-surface-border hover:bg-surface-hover",
                      FOCUS_RING,
                    )}
                  >
                    <span
                      title={featureTruthDetail(feature.single_truth, locale)}
                      className={cx(
                        "mt-1.5 size-2 shrink-0 rounded-full",
                        TRUTH_INFO[feature.single_truth.kind].dot,
                      )}
                    />
                    <span className="min-w-0 flex-1">
                      <span className="flex items-center gap-1.5">
                        <span className="truncate text-caption font-medium text-foreground">
                          {titleText}
                        </span>
                        {feature.blocked && (
                          <OctagonAlert
                            size={11}
                            className="shrink-0 text-destructive"
                            aria-label={tr(locale, "已阻塞", "Blocked")}
                          />
                        )}
                      </span>
                      {summaryText && (
                        <span className="block truncate text-micro text-muted-foreground">
                          {summaryText}
                        </span>
                      )}
                    </span>
                    <span
                      className={cx(
                        "tnum shrink-0 pt-0.5 text-micro",
                        feature.single_truth.kind === "unverified_live_drift"
                          ? "font-medium text-destructive"
                          : "text-faint-foreground",
                      )}
                    >
                      {feature.files.length > 0 && feature.single_truth.kind !== "unverified_live_drift"
                        ? tr(locale, `${feature.files.length} 文件`, `${feature.files.length}f`)
                        : featureTruthLabel(feature.single_truth.kind, locale)}
                    </span>
                  </button>
                  <button
                    type="button"
                    onClick={() => onJumpToMindMap(feature.id)}
                    title={tr(locale, `在导图中定位 ${titleText}`, `Locate ${titleText} in mind map`)}
                    aria-label={tr(locale, `在导图中定位 ${titleText}`, `Locate ${titleText} in mind map`)}
                    className={cx(
                      "grid w-7 shrink-0 place-items-center rounded-control border border-transparent text-muted-foreground transition-colors hover:border-surface-border hover:bg-surface-hover hover:text-foreground",
                      FOCUS_RING,
                    )}
                  >
                    <Network size={12} aria-hidden="true" />
                  </button>
                </li>
              );
            })}
          </ul>

          {hasOverflow && (
            <button
              type="button"
              onClick={onToggleExpand}
              className={cx(
                "mt-0.5 inline-flex items-center justify-center gap-1 rounded-control py-1 text-micro font-medium text-info hover:bg-surface-hover",
                FOCUS_RING,
              )}
            >
              {expanded ? (
                <>
                  <ChevronUp size={12} aria-hidden="true" />
                  {tr(locale, "收起其余子能力", "Collapse")}
                </>
              ) : (
                <>
                  <ChevronDown size={12} aria-hidden="true" />
                  {tr(
                    locale,
                    `展开全部（另有 ${hiddenCount} 项）`,
                    `Show all (+${hiddenCount} more)`,
                  )}
                </>
              )}
            </button>
          )}
        </div>
      )}
    </article>
  );
}
