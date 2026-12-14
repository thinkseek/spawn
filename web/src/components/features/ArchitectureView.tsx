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

import {
  entityRelationRole,
  type ArchitectureEntityCard,
  type ArchitectureModel,
  type EntityRelationRole,
} from "../../architectureModel";
import {
  TRUTH_INFO,
  emptySingleTruthCounts,
  featureSummary,
  featureTitle,
  featureTruthDetail,
  featureTruthLabel,
  type FeatureLocale,
} from "../../features";
import { useToggleSet } from "../../hooks/useCommon";
import { Card, FOCUS_RING, ToneChip, cx, useLocale } from "../ui";
import { TruthBar } from "./ActiveSpineView";

export interface ArchitectureViewProps {
  model: ArchitectureModel;
  selectedNodeId: string | null;
  onSelectFeature: (featureId: string) => void;
  onJumpToMindMap: (featureId: string) => void;
}

const SUB_CAP_PREVIEW_LIMIT = 4;
const entityTitle = (e: ArchitectureEntityCard, locale: FeatureLocale) =>
  locale === "zh" ? e.titleZh : e.titleEn;

const ROLE_RING: Record<EntityRelationRole, string> = {
  focused: "border-accent-ink ring-2 ring-accent-ink/25 shadow-raised",
  upstream: "border-info shadow-raised",
  downstream: "border-success shadow-raised",
  neutral: "border-surface-border hover:border-line-strong",
};

const ROLE_BADGE: Record<Exclude<EntityRelationRole, "neutral">, [string, string, string]> = {
  focused: ["当前聚焦", "Focused", "bg-surface-selected text-foreground"],
  upstream: ["上游依赖", "Upstream", "bg-info-tint text-info"],
  downstream: ["服务下游", "Downstream", "bg-ok-tint text-success"],
};

export function ArchitectureView(p: ArchitectureViewProps) {
  const { model, selectedNodeId, onSelectFeature, onJumpToMindMap } = p;
  const { locale, t } = useLocale();
  const [focusedEntityId, setFocusedEntityId] = useState<string | null>(null);
  const [expandedCards, toggleExpandCard] = useToggleSet();

  useEffect(() => {
    if (focusedEntityId && !model.entityById[focusedEntityId]) setFocusedEntityId(null);
  }, [focusedEntityId, model.entityById]);

  const focusedEntity = focusedEntityId ? (model.entityById[focusedEntityId] ?? null) : null;
  const totalEntities = useMemo(
    () => model.layers.reduce((s, l) => s + l.entities.length, 0),
    [model.layers],
  );
  const flowLayers = useMemo(
    () =>
      model.layers
        .filter((l) => l.id !== "foundation")
        .map((layer) => {
          const counts = emptySingleTruthCounts();
          let total = 0;
          for (const e of layer.entities) {
            total += e.totalFeatures;
            for (const k of Object.keys(counts) as Array<keyof typeof counts>) {
              counts[k] += e.truthCounts[k];
            }
          }
          return {
            id: layer.id,
            title: locale === "zh" ? layer.titleZh : layer.titleEn,
            counts,
            total,
          };
        }),
    [model.layers, locale],
  );

  const namesOf = (ids: string[]) =>
    ids
      .map((id) => model.entityById[id])
      .filter(Boolean)
      .map((e) => entityTitle(e, locale))
      .join(" · ");

  if (model.layers.length === 0) {
    return (
      <div
        data-architecture-view="true"
        className="grid flex-1 place-items-center rounded-card border border-surface-border bg-surface p-8 text-center text-label text-muted-foreground"
      >
        {t("当前任务暂无可展示的架构实体。", "No architecture entities available for this mission.")}
      </div>
    );
  }

  return (
    <div data-architecture-view="true" className="flex min-w-0 flex-1 flex-col gap-4">
      <Card className="shrink-0 px-4 py-3">
        <div className="flex min-w-0 flex-wrap items-center gap-x-3 gap-y-2">
          <div className="flex min-w-0 items-center gap-2 text-label font-semibold text-foreground">
            <Layers size={14} className="shrink-0 text-info" aria-hidden="true" />
            <span>
              {model.mode === "canonical"
                ? t("系统架构实体与职责边界", "System Architecture Entities & Responsibilities")
                : t("领域实体与职责分布", "Domain Entities & Responsibilities")}
            </span>
          </div>
          <div className="tnum flex flex-wrap items-center gap-x-3 gap-y-1 text-caption text-muted-foreground">
            {model.mode === "canonical" ? (
              <>
                <span>{t(`${model.runtimeLayerCount} 个运行层`, `${model.runtimeLayerCount} layers`)}</span>
                <span>{t(`${model.runtimeEntityCount} 个核心实体`, `${model.runtimeEntityCount} runtime entities`)}</span>
                {model.foundationEntityCount > 0 && (
                  <span>{t(`另含 ${model.foundationEntityCount} 组工程底座`, `+${model.foundationEntityCount} foundation`)}</span>
                )}
              </>
            ) : (
              <span>{t(`${totalEntities} 个领域实体`, `${totalEntities} entities`)}</span>
            )}
            <span>{t(`${model.totalMappedFeatures} 项子能力`, `${model.totalMappedFeatures} capabilities`)}</span>
            {model.totalFiles > 0 && (
              <span>{t(`${model.totalFiles} 个代码文件`, `${model.totalFiles} files`)}</span>
            )}
          </div>
          <span className="ml-auto text-caption text-faint-foreground">
            {t(
              "点击实体高亮上下游依赖，点击子能力查看详情或定位导图",
              "Click an entity to trace upstream/downstream boundaries, or inspect any capability",
            )}
          </span>
        </div>

        {flowLayers.length > 1 && (
          <div
            data-architecture-flow-strip="true"
            className="mt-3 flex min-w-0 flex-wrap items-center gap-1.5 border-t border-surface-border pt-3"
          >
            {flowLayers.map((layer, idx) => (
              <Fragment key={layer.id}>
                {idx > 0 && <ArrowRight size={11} className="shrink-0 text-faint-foreground" aria-hidden="true" />}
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
                  <TruthBar counts={layer.counts} className="h-1.5 w-10 shrink-0" minWidth="min-w-[2px]" />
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
            className="mt-3 flex min-w-0 flex-wrap items-center gap-2 border-t border-surface-border pt-3 text-caption"
          >
            <span className="rounded-chip bg-surface-selected px-2 py-0.5 font-semibold text-foreground">
              {entityTitle(focusedEntity, locale)}
            </span>
            {(
              [
                [focusedEntity.upstreamEntityIds, ArrowUp, t("上游依赖：", "Depends on:"), "text-info", "bg-info-tint text-info"],
                [focusedEntity.downstreamEntityIds, ArrowDown, t("服务下游：", "Serves:"), "text-success", "bg-ok-tint text-success"],
              ] as const
            ).map(
              ([ids, Icon, label, labelCls, chipCls]) =>
                ids.length > 0 && (
                  <div key={label} className="flex flex-wrap items-center gap-1">
                    <span className={cx("inline-flex items-center gap-0.5 text-micro font-medium", labelCls)}>
                      <Icon size={11} aria-hidden="true" />
                      {label}
                    </span>
                    {ids.map((id) => {
                      const target = model.entityById[id];
                      return target ? (
                        <button
                          key={id}
                          type="button"
                          onClick={() => setFocusedEntityId(id)}
                          className={cx("rounded-chip px-1.5 py-0.5 text-micro font-medium hover:underline", chipCls, FOCUS_RING)}
                        >
                          {entityTitle(target, locale)}
                        </button>
                      ) : null;
                    })}
                  </div>
                ),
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
              {t("清除聚焦", "Clear focus")}
            </button>
          </div>
        )}
      </Card>

      <div className="flex flex-col gap-4">
        {model.layers.map((layer, index) => {
          const next = model.layers[index + 1] ?? null;
          const downFlow = locale === "zh" ? layer.flowDownZh : layer.flowDownEn;
          const upFlow = locale === "zh" ? layer.flowUpZh : layer.flowUpEn;
          const showHandoff =
            next !== null &&
            layer.id !== "foundation" &&
            next.id !== "foundation" &&
            Boolean(layer.flowDownZh || layer.flowUpZh);
          const showSplit = next !== null && layer.id !== "foundation" && next.id === "foundation";
          return (
            <Fragment key={layer.id}>
              <section
                aria-label={locale === "zh" ? layer.titleZh : layer.titleEn}
                data-architecture-layer={layer.id}
                className="flex min-w-0 flex-col gap-3 rounded-card border border-surface-border bg-inset/70 p-4"
              >
                <header className="flex flex-wrap items-baseline gap-x-2.5 gap-y-1 px-0.5">
                  <h2 className="text-label font-semibold text-foreground">
                    {locale === "zh" ? layer.titleZh : layer.titleEn}
                  </h2>
                  <p className="text-caption text-muted-foreground">
                    {locale === "zh" ? layer.subtitleZh : layer.subtitleEn}
                  </p>
                </header>
                <div className={cx("grid grid-cols-1 gap-4", layer.entities.length > 1 && "md:grid-cols-2")}>
                  {layer.entities.map((entity) => {
                    const role = entityRelationRole(focusedEntityId, entity.id, model.entityById);
                    const expanded = expandedCards.has(entity.id);
                    const hasOverflow = entity.features.length > SUB_CAP_PREVIEW_LIMIT;
                    const shownFeatures = expanded || !hasOverflow ? entity.features : entity.features.slice(0, SUB_CAP_PREVIEW_LIMIT);
                    const hiddenCount = entity.features.length - shownFeatures.length;
                    const roleBadge = role === "neutral" ? null : ROLE_BADGE[role];
                    return (
                      <article
                        key={entity.id}
                        data-architecture-entity={entity.id}
                        data-entity-role={role}
                        className={cx(
                          "flex min-w-0 flex-col gap-3 rounded-card border bg-surface p-4 shadow-card transition-[border-color,box-shadow,opacity]",
                          ROLE_RING[role],
                          focusedEntityId !== null && role === "neutral" && "opacity-55",
                        )}
                      >
                        <button
                          type="button"
                          onClick={() => setFocusedEntityId((p) => (p === entity.id ? null : entity.id))}
                          aria-pressed={role === "focused"}
                          className={cx(
                            "flex w-full flex-col gap-1.5 rounded-control text-left transition-colors hover:bg-surface-hover/60",
                            FOCUS_RING,
                          )}
                        >
                          <div className="flex w-full flex-wrap items-start gap-2">
                            <div className="min-w-0 flex-1">
                              <div className="flex flex-wrap items-center gap-1.5">
                                <h3 className="text-body font-semibold text-foreground">
                                  {entityTitle(entity, locale)}
                                </h3>
                                {roleBadge && (
                                  <span className={cx("rounded-chip px-1.5 py-px text-micro font-medium", roleBadge[2])}>
                                    {t(roleBadge[0], roleBadge[1])}
                                  </span>
                                )}
                              </div>
                              <p className="mt-0.5 text-micro text-faint-foreground">
                                {locale === "zh" ? entity.carrierZh : entity.carrierEn}
                              </p>
                            </div>
                            <div className="tnum flex shrink-0 flex-wrap items-center gap-1.5 text-micro">
                              {entity.blockedCount > 0 && (
                                <ToneChip tone="fail" className="gap-0.5">
                                  <OctagonAlert size={11} aria-hidden="true" />
                                  {entity.blockedCount}
                                </ToneChip>
                              )}
                              {entity.truthCounts.unverified_live_drift > 0 && (
                                <span
                                  data-drift-warning="true"
                                  className="inline-flex items-center gap-0.5 rounded-chip bg-fail-tint px-1.5 py-px font-medium text-destructive"
                                >
                                  <ShieldAlert size={11} aria-hidden="true" />
                                  {t(`${entity.truthCounts.unverified_live_drift} 漂移`, `${entity.truthCounts.unverified_live_drift} drift`)}
                                </span>
                              )}
                              {entity.truthCounts.verified > 0 && (
                                <ToneChip tone="info">
                                  {t(`已验 ${entity.truthCounts.verified}`, `Verified ${entity.truthCounts.verified}`)}
                                </ToneChip>
                              )}
                              <span
                                data-truth-count="live"
                                className="rounded-chip bg-ok-tint px-1.5 py-px font-medium text-success"
                              >
                                {t(`已上线 ${entity.truthCounts.live}/${entity.totalFeatures}`, `Live ${entity.truthCounts.live}/${entity.totalFeatures}`)}
                              </span>
                              {entity.totalFiles > 0 && (
                                <span className="text-faint-foreground">
                                  {t(`${entity.totalFiles} 文件`, `${entity.totalFiles} files`)}
                                </span>
                              )}
                            </div>
                          </div>
                          <TruthBar counts={entity.truthCounts} className="h-1.5 w-full" minWidth="" />
                        </button>

                        <div className="flex flex-col gap-2 rounded-control bg-page-canvas/70 px-3 py-2.5">
                          <div className="text-caption leading-snug text-foreground">
                            <span className="mr-1.5 text-micro font-medium text-faint-foreground">
                              {t("职责", "Role")}
                            </span>
                            {locale === "zh" ? entity.responsibilityZh : entity.responsibilityEn}
                          </div>
                          <div className="flex items-start gap-1.5 text-micro leading-snug text-muted-foreground">
                            <ShieldAlert size={12} className="mt-0.5 shrink-0 text-faint-foreground" aria-hidden="true" />
                            <span>
                              <strong className="font-medium text-foreground">{t("边界：", "Boundary: ")}</strong>
                              {locale === "zh" ? entity.boundaryZh : entity.boundaryEn}
                            </span>
                          </div>
                        </div>

                        {(entity.upstreamEntityIds.length > 0 || entity.downstreamEntityIds.length > 0) && (
                          <div className="flex flex-wrap items-center gap-x-3 gap-y-1 text-micro text-muted-foreground">
                            {entity.upstreamEntityIds.length > 0 && (
                              <span className="inline-flex flex-wrap items-center gap-1">
                                <span className="text-faint-foreground">{t("依赖：", "Uses:")}</span>
                                <span>{namesOf(entity.upstreamEntityIds)}</span>
                              </span>
                            )}
                            {entity.downstreamEntityIds.length > 0 && (
                              <span className="inline-flex flex-wrap items-center gap-1">
                                <ArrowRight size={10} className="text-faint-foreground" aria-hidden="true" />
                                <span className="text-faint-foreground">{t("供给：", "Feeds:")}</span>
                                <span>{namesOf(entity.downstreamEntityIds)}</span>
                              </span>
                            )}
                          </div>
                        )}

                        {entity.features.length > 0 && (
                          <div className="flex flex-col gap-1.5 border-t border-surface-border pt-3">
                            <div className="flex items-center justify-between px-0.5 text-micro text-faint-foreground">
                              <span>{t("包含子能力", "Capabilities")}</span>
                              <span className="tnum">
                                {t(`共 ${entity.features.length} 项`, `${entity.features.length} total`)}
                              </span>
                            </div>
                            <ul className="flex flex-col gap-1">
                              {shownFeatures.map((f) => {
                                const titleText = featureTitle(f, locale);
                                const summaryText = featureSummary(f, locale);
                                const isSelected = selectedNodeId === f.id;
                                const locateLabel = t(`在导图中定位 ${titleText}`, `Locate ${titleText} in mind map`);
                                return (
                                  <li key={f.id} className="flex min-w-0 items-stretch gap-1">
                                    <button
                                      type="button"
                                      onClick={() => onSelectFeature(f.id)}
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
                                        title={featureTruthDetail(f.single_truth, locale)}
                                        className={cx("mt-1.5 size-2 shrink-0 rounded-full", TRUTH_INFO[f.single_truth.kind].dot)}
                                      />
                                      <span className="min-w-0 flex-1">
                                        <span className="flex items-center gap-1.5">
                                          <span className="truncate text-caption font-medium text-foreground">{titleText}</span>
                                          {f.blocked && (
                                            <OctagonAlert size={11} className="shrink-0 text-destructive" aria-label={t("已阻塞", "Blocked")} />
                                          )}
                                        </span>
                                        {summaryText && (
                                          <span className="block truncate text-micro text-muted-foreground">{summaryText}</span>
                                        )}
                                      </span>
                                      <span
                                        className={cx(
                                          "tnum shrink-0 pt-0.5 text-micro",
                                          f.single_truth.kind === "unverified_live_drift"
                                            ? "font-medium text-destructive"
                                            : "text-faint-foreground",
                                        )}
                                      >
                                        {f.files.length > 0 && f.single_truth.kind !== "unverified_live_drift"
                                          ? t(`${f.files.length} 文件`, `${f.files.length}f`)
                                          : featureTruthLabel(f.single_truth.kind, locale)}
                                      </span>
                                    </button>
                                    <button
                                      type="button"
                                      onClick={() => onJumpToMindMap(f.id)}
                                      title={locateLabel}
                                      aria-label={locateLabel}
                                      className={cx(
                                        "grid w-7 shrink-0 place-items-center rounded-control",
                                        "border border-transparent text-muted-foreground transition-colors",
                                        "hover:border-surface-border hover:bg-surface-hover hover:text-foreground",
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
                                onClick={() => toggleExpandCard(entity.id)}
                                className={cx(
                                  "mt-0.5 inline-flex items-center justify-center gap-1 rounded-control py-1 text-micro font-medium text-info hover:bg-surface-hover",
                                  FOCUS_RING,
                                )}
                              >
                                {expanded ? <ChevronUp size={12} aria-hidden="true" /> : <ChevronDown size={12} aria-hidden="true" />}
                                {expanded
                                  ? t("收起其余子能力", "Collapse")
                                  : t(`展开全部（另有 ${hiddenCount} 项）`, `Show all (+${hiddenCount} more)`)}
                              </button>
                            )}
                          </div>
                        )}
                      </article>
                    );
                  })}
                </div>
              </section>
              {showHandoff && (
                <div
                  aria-hidden="true"
                  className="flex flex-wrap items-center justify-center gap-x-4 gap-y-1 py-0.5 text-micro text-muted-foreground"
                >
                  {downFlow && (
                    <span className="inline-flex items-center gap-1 rounded-chip border border-surface-border bg-surface px-2.5 py-0.5">
                      <ArrowDown size={11} className="text-info" />
                      {downFlow}
                    </span>
                  )}
                  {upFlow && (
                    <span className="inline-flex items-center gap-1 rounded-chip border border-surface-border bg-surface px-2.5 py-0.5">
                      <ArrowUp size={11} className="text-success" />
                      {upFlow}
                    </span>
                  )}
                </div>
              )}
              {showSplit && (
                <div className="flex items-center gap-3 px-2 py-1 text-micro text-faint-foreground">
                  <div className="h-px flex-1 bg-surface-border" />
                  <span>{t("工程支撑与跨层专项", "Engineering Foundation & Initiatives")}</span>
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
