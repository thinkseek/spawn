import {
  ArrowLeft,
  ArrowRight,
  ArrowUpRight,
  Check,
  Circle,
  ExternalLink,
  FileCode,
  GitBranch,
  Link2,
  OctagonAlert,
  UserRoundX,
  X,
} from "lucide-react";

import { clockTime, relativeTime } from "../../format";
import type {
  Feature,
  FeatureDeploy,
  FeatureLanding,
  FeatureLocale,
  FeatureMission,
  FeatureSource,
  FeatureTask,
} from "../../features";
import {
  STATE_INFO,
  STATES,
  blockerText,
  deployNote,
  featureKindLabel,
  featureSummary,
  featureTitle,
  missionText,
  gapText,
  isExternal,
  landingLabel,
  newestVerification,
  objectiveName,
  ownerText,
  relationLabel,
  sourceLabel,
  stateLabel,
  verificationNote,
} from "../../features";
import type {
  FeatureMindMapTree,
  FileIndex,
  MindMapTreeNode,
  RelationIndex,
} from "../../featuresGraph";
import type { FeatureTruthResponse } from "../../featureCoverage";
import { featureTruthSummaryFor, purityCodeLabel } from "../../featureCoverage";
import { RELATION_META, getSharedCoOwners, mindMapNodeTitle } from "../../featuresGraph";
import { FOCUS_RING, cx, tr, useLocale } from "../ui";

export interface FeatureInspectorProps {
  mission: FeatureMission;
  node: MindMapTreeNode;
  tree: FeatureMindMapTree;
  fileIndex: FileIndex;
  relationIndex: RelationIndex;
  truth?: FeatureTruthResponse | null;
  wideAt?: "lg" | "xl";
  /** Floating over the fullscreen mind map: fill the overlay's width. */
  overlay?: boolean;
  onSelectNode: (nodeId: string) => void;
  onOpenSession: (sessionId: string) => void;
  onClose: () => void;
}

/** Detail side-panel for the selected Mind Map node (feature, branch cluster,
 * or mission root). Surfaces all 4 independent state booleans, typed outgoing &
 * incoming links, many-to-many shared files, owner session link, evidence,
 * provenance sources, gaps, and blockers. */
export function FeatureInspector({
  mission,
  node,
  tree,
  fileIndex,
  relationIndex,
  truth = null,
  wideAt = "lg",
  overlay = false,
  onSelectNode,
  onOpenSession,
  onClose,
}: FeatureInspectorProps) {
  const { locale } = useLocale();
  const truthSummary = node.feature ? featureTruthSummaryFor(truth, node.feature.id) : null;
  const title = mindMapNodeTitle(node, locale, missionText(mission, locale));
  return (
    <aside
      aria-label={tr(locale, `详情：${title}`, `Inspector: ${title}`)}
      className={cx(
        "flex h-full w-full flex-col bg-surface",
        overlay
          ? "min-h-0"
          : cx(
              "border-l border-surface-border",
              wideAt === "xl" ? "xl:w-[420px] xl:shrink-0" : "lg:w-[390px] xl:w-[420px] lg:shrink-0",
            ),
      )}
    >
      <header className="flex shrink-0 items-start gap-2 border-b border-surface-border px-4 py-3">
        <div className="min-w-0 flex-1">
          <div className="flex flex-wrap items-center gap-1.5">
            {node.feature ? (
              <>
                <span
                  className={cx(
                    "inline-flex items-center gap-1 rounded-chip px-1.5 py-px text-micro font-medium ring-1 ring-inset",
                    STATE_INFO[node.feature.state].badge,
                  )}
                >
                  <span className={cx("size-1.5 rounded-full", STATE_INFO[node.feature.state].dot)} />
                  {stateLabel(node.feature.state, locale)}
                </span>
                <span
                  title={node.feature.kind}
                  className="rounded-chip bg-muted px-1.5 py-px text-micro text-muted-foreground"
                >
                  {featureKindLabel(node.feature.kind, locale)}
                </span>
                {node.feature.complete && (
                  <span className="rounded-chip bg-ok-tint px-1.5 py-px text-micro font-medium text-success">
                    {tr(locale, "已完成", "complete")}
                  </span>
                )}
                {node.feature.live && !node.feature.verified && (
                  <span className="rounded-chip bg-wait-tint px-1.5 py-px text-micro text-warning">
                    {tr(locale, "已上线但未验证", "unverified live")}
                  </span>
                )}
                {truthSummary && (
                  <span
                    className={cx(
                      "rounded-chip px-1.5 py-px text-micro font-medium",
                      truthSummary.status === "error"
                        ? "bg-fail-tint text-destructive"
                        : truthSummary.status === "warn"
                          ? "bg-wait-tint text-warning"
                          : "bg-ok-tint text-success",
                    )}
                  >
                    {truthSummary.status === "error"
                      ? tr(
                          locale,
                          `依赖真相/纯度：${truthSummary.truthErrors + truthSummary.purityErrors} 个错误`,
                          `truth/purity: ${truthSummary.truthErrors + truthSummary.purityErrors} err`,
                        )
                      : truthSummary.status === "warn"
                        ? tr(
                            locale,
                            `依赖真相：${truthSummary.truthWarnings + truthSummary.purityWarnings} 个警告`,
                            `truth: ${truthSummary.truthWarnings + truthSummary.purityWarnings} warn`,
                          )
                        : tr(locale, "依赖真相无异常", "truth clean")}
                  </span>
                )}
              </>
            ) : (
              <span className="rounded-chip bg-surface-selected px-1.5 py-px text-micro font-medium text-muted-foreground">
                {node.nodeKind === "mission"
                  ? tr(locale, `任务 #${mission.id}`, `Mission #${mission.id}`)
                  : tr(locale, "分支分组", "Branch group")}
              </span>
            )}
          </div>
          <h2
            className="mt-1.5 text-body font-semibold text-foreground"
            title={node.feature && title !== node.feature.title ? node.feature.title : undefined}
          >
            {title}
          </h2>
          {node.feature && title !== node.feature.title && (
            <p className="mt-0.5 text-caption text-muted-foreground">{node.feature.title}</p>
          )}
          <p className="mt-0.5 truncate font-mono text-micro text-faint-foreground" title={node.id}>
            {node.id}
          </p>
        </div>
        <button
          type="button"
          onClick={onClose}
          aria-label={tr(locale, "关闭详情", "Close inspector")}
          title={tr(locale, "关闭详情（Esc）", "Close inspector (Esc)")}
          className={cx(
            "grid size-7 shrink-0 place-items-center rounded-control text-muted-foreground hover:bg-surface-hover hover:text-foreground",
            FOCUS_RING,
          )}
        >
          <X size={15} />
        </button>
      </header>

      <div className="min-h-0 flex-1 overflow-y-auto px-4 py-3.5">
        {node.feature ? (
          <FeatureDetailBody
            feature={node.feature}
            mission={mission}
            tree={tree}
            fileIndex={fileIndex}
            relationIndex={relationIndex}
            truthSummary={truthSummary}
            locale={locale}
            onSelectNode={onSelectNode}
            onOpenSession={onOpenSession}
          />
        ) : (
          <GroupDetailBody
            node={node}
            mission={mission}
            tree={tree}
            fileIndex={fileIndex}
            relationIndex={relationIndex}
            locale={locale}
            onSelectNode={onSelectNode}
          />
        )}
      </div>
    </aside>
  );
}

function FeatureDetailBody({
  feature,
  mission,
  tree,
  fileIndex,
  relationIndex,
  truthSummary,
  locale,
  onSelectNode,
  onOpenSession,
}: {
  feature: Feature;
  mission: FeatureMission;
  tree: FeatureMindMapTree;
  fileIndex: FileIndex;
  relationIndex: RelationIndex;
  truthSummary: ReturnType<typeof featureTruthSummaryFor>;
  locale: FeatureLocale;
  onSelectNode: (nodeId: string) => void;
  onOpenSession: (sessionId: string) => void;
}) {
  const outgoing = relationIndex.outgoing[feature.id] ?? [];
  const incoming = relationIndex.incoming[feature.id] ?? [];
  const newest = newestTask(feature);
  const parentNode = feature.parent ? tree.nodes[feature.parent] : null;
  const childIds = tree.nodes[feature.id]?.children ?? [];
  const summary = featureSummary(feature, locale);
  const nameOf = (node: { title: string; feature: Feature | null } | undefined, fallback: string) =>
    node?.feature ? featureTitle(node.feature, locale) : (node?.title ?? fallback);

  return (
    <div className="flex flex-col gap-4">
      {summary && <p className="text-label text-muted-foreground">{summary}</p>}

      {feature.blocked && (
        <div className="flex items-start gap-2 rounded-control border border-destructive/30 bg-fail-tint px-3 py-2 text-caption text-destructive">
          <OctagonAlert size={14} className="mt-0.5 shrink-0" />
          <span className="min-w-0">{blockerText(feature.blocked)}</span>
        </div>
      )}

      {/* Planned is "not implemented"; implemented, verified and live are
          independent evidence (live does not imply verified). */}
      <InspectorSection title={tr(locale, "状态证据", "State evidence")}>
        <div className="grid grid-cols-2 gap-1.5">
          {(
            [
              ["planned", stateLabel("planned", locale), !feature.implemented],
              ["implemented", stateLabel("implemented", locale), feature.implemented],
              ["verified", stateLabel("verified", locale), feature.verified],
              ["live", stateLabel("live", locale), feature.live],
            ] as const
          ).map(([key, label, value]) => (
            <div
              key={key}
              className={cx(
                "flex items-center justify-between rounded-control border px-2.5 py-1.5 text-caption",
                value
                  ? "border-surface-border bg-surface-selected text-foreground"
                  : "border-surface-border/70 bg-page-canvas text-faint-foreground",
              )}
            >
              <span className="inline-flex items-center gap-1.5">
                <span
                  className={cx(
                    "size-1.5 rounded-full",
                    value ? STATE_INFO[key].dot : "bg-surface-border",
                  )}
                />
                {label}
              </span>
              <span className="inline-flex items-center gap-0.5 font-mono text-micro">
                {value ? <Check size={11} className="text-success" /> : <Circle size={9} />}
                {value ? tr(locale, "是", "yes") : tr(locale, "否", "no")}
              </span>
            </div>
          ))}
        </div>
      </InspectorSection>

      {/* Hierarchy & Tags */}
      {(parentNode || childIds.length > 0 || feature.tags.length > 0) && (
        <InspectorSection title={tr(locale, "层级与标签", "Hierarchy & tags")} icon={<GitBranch size={12} />}>
          <div className="flex flex-col gap-2">
            {parentNode && (
              <div className="flex items-center gap-2 text-caption">
                <span className="text-faint-foreground">{tr(locale, "上级", "Parent")}</span>
                <button
                  type="button"
                  onClick={() => onSelectNode(parentNode.id)}
                  className={cx(
                    "inline-flex min-w-0 items-center gap-1 rounded-chip bg-surface-selected px-2 py-0.5 text-caption text-info hover:underline",
                    FOCUS_RING,
                  )}
                >
                  <span className="truncate">{nameOf(parentNode, parentNode.id)}</span>
                  <ArrowUpRight size={11} className="shrink-0" />
                </button>
              </div>
            )}
            {childIds.length > 0 && (
              <div className="flex flex-wrap items-center gap-1">
                <span className="mr-1 text-caption text-faint-foreground">
                  {tr(locale, `下级（${childIds.length}）`, `Children (${childIds.length})`)}
                </span>
                {childIds.slice(0, 8).map((childId) => {
                  const child = tree.nodes[childId];
                  if (!child) return null;
                  return (
                    <button
                      key={childId}
                      type="button"
                      onClick={() => onSelectNode(childId)}
                      className={cx(
                        "inline-flex max-w-full items-center gap-1 rounded-chip bg-muted px-2 py-0.5 text-micro text-foreground hover:bg-surface-hover",
                        FOCUS_RING,
                      )}
                    >
                      {child.feature && (
                        <span
                          className={cx("size-1.5 rounded-full", STATE_INFO[child.feature.state].dot)}
                        />
                      )}
                      <span className="truncate">{nameOf(child, childId)}</span>
                    </button>
                  );
                })}
                {childIds.length > 8 && (
                  <span className="text-micro text-faint-foreground">
                    {tr(locale, `另有 ${childIds.length - 8} 项`, `+${childIds.length - 8} more`)}
                  </span>
                )}
              </div>
            )}
            {feature.tags.length > 0 && (
              <div className="flex flex-wrap gap-1">
                {feature.tags.map((tag) => (
                  <span
                    key={tag}
                    className="rounded-chip bg-muted px-1.5 py-px font-mono text-micro text-muted-foreground"
                  >
                    #{tag}
                  </span>
                ))}
              </div>
            )}
          </div>
        </InspectorSection>
      )}

      {/* Typed Feature Links */}
      <InspectorSection
        title={tr(
          locale,
          `能力关联（${outgoing.length + incoming.length}）`,
          `Typed feature links (${outgoing.length + incoming.length})`,
        )}
        icon={<Link2 size={12} />}
      >
        {outgoing.length === 0 && incoming.length === 0 ? (
          <p className="text-caption text-faint-foreground">
            {tr(locale, "未声明任何能力关联。", "No typed links declared.")}
          </p>
        ) : (
          <div className="flex flex-col gap-2">
            {outgoing.length > 0 && (
              <div className="flex flex-col gap-1">
                <p className="text-micro font-medium text-faint-foreground">
                  {tr(locale, "本能力 → 其他能力", "Outgoing")}
                </p>
                {outgoing.map((rel) => {
                  const meta = RELATION_META[rel.kind];
                  const targetFeature = rel.targetFeature;
                  return (
                    <button
                      key={`out:${rel.kind}:${rel.target}`}
                      type="button"
                      onClick={() => onSelectNode(rel.target)}
                      className={cx(
                        "flex w-full items-center gap-2 rounded-control border border-surface-border bg-page-canvas px-2.5 py-1.5 text-left transition-colors hover:bg-surface-hover",
                        FOCUS_RING,
                      )}
                    >
                      <ArrowRight size={11} className="shrink-0 text-faint-foreground" />
                      <span
                        className={cx(
                          "shrink-0 rounded-chip px-1.5 py-px text-micro font-medium",
                          meta.badgeClass,
                        )}
                      >
                        {relationLabel(rel.kind, locale)}
                      </span>
                      <span
                        className="min-w-0 flex-1 truncate text-caption text-foreground"
                        title={rel.target}
                      >
                        {targetFeature ? featureTitle(targetFeature, locale) : rel.target}
                      </span>
                      {targetFeature && (
                        <span
                          title={stateLabel(targetFeature.state, locale)}
                          className={cx(
                            "size-2 shrink-0 rounded-full",
                            STATE_INFO[targetFeature.state].dot,
                          )}
                        />
                      )}
                      {rel.label && (
                        <span className="hidden max-w-[110px] truncate text-micro text-faint-foreground sm:inline">
                          {rel.label}
                        </span>
                      )}
                    </button>
                  );
                })}
              </div>
            )}

            {incoming.length > 0 && (
              <div className="flex flex-col gap-1">
                <p className="text-micro font-medium text-faint-foreground">
                  {tr(locale, "其他能力 → 本能力", "Incoming")}
                </p>
                {incoming.map((rel) => {
                  const meta = RELATION_META[rel.kind];
                  const sourceFeature = rel.sourceFeature;
                  return (
                    <button
                      key={`in:${rel.kind}:${rel.source}`}
                      type="button"
                      onClick={() => onSelectNode(rel.source)}
                      className={cx(
                        "flex w-full items-center gap-2 rounded-control border border-surface-border bg-page-canvas px-2.5 py-1.5 text-left transition-colors hover:bg-surface-hover",
                        FOCUS_RING,
                      )}
                    >
                      <ArrowLeft size={11} className="shrink-0 text-faint-foreground" />
                      <span
                        className={cx(
                          "shrink-0 rounded-chip px-1.5 py-px text-micro font-medium",
                          meta.badgeClass,
                        )}
                      >
                        {relationLabel(rel.kind, locale, true)}
                      </span>
                      <span
                        className="min-w-0 flex-1 truncate text-caption text-foreground"
                        title={rel.source}
                      >
                        {sourceFeature ? featureTitle(sourceFeature, locale) : rel.source}
                      </span>
                      {sourceFeature && (
                        <span
                          title={stateLabel(sourceFeature.state, locale)}
                          className={cx(
                            "size-2 shrink-0 rounded-full",
                            STATE_INFO[sourceFeature.state].dot,
                          )}
                        />
                      )}
                    </button>
                  );
                })}
              </div>
            )}
          </div>
        )}
      </InspectorSection>

      {/* Linked Files (with multi-feature shared file co-owners) */}
      <InspectorSection
        title={tr(locale, `关联文件（${feature.files.length}）`, `Linked files (${feature.files.length})`)}
        icon={<FileCode size={12} />}
      >
        {feature.files.length === 0 ? (
          <p className="text-caption text-faint-foreground">
            {tr(locale, "尚未映射任何仓库文件。", "No repo files mapped.")}
          </p>
        ) : (
          <ul className="flex flex-col gap-1.5">
            {feature.files.map((filePath) => {
              const coOwners = getSharedCoOwners(fileIndex, filePath, feature.id);
              const isShared = coOwners.length > 0;
              return (
                <li
                  key={filePath}
                  className={cx(
                    "rounded-control border px-2.5 py-1.5",
                    isShared
                      ? "border-info/30 bg-info-tint/35"
                      : "border-surface-border bg-page-canvas",
                  )}
                >
                  <div className="flex items-center gap-1.5">
                    <span
                      className="min-w-0 flex-1 truncate font-mono text-micro text-foreground"
                      title={filePath}
                    >
                      {filePath}
                    </span>
                    {isShared && (
                      <span className="shrink-0 rounded-chip bg-info-tint px-1.5 py-px text-micro font-medium text-info">
                        {tr(locale, `共享（${coOwners.length + 1}）`, `shared (${coOwners.length + 1})`)}
                      </span>
                    )}
                  </div>
                  {isShared && (
                    <div className="mt-1.5 flex flex-wrap items-center gap-1">
                      <span className="text-micro text-faint-foreground">
                        {tr(locale, "同时属于：", "Also in:")}
                      </span>
                      {coOwners.map((coOwner) => (
                        <button
                          key={coOwner.id}
                          type="button"
                          onClick={() => onSelectNode(coOwner.id)}
                          className={cx(
                            "inline-flex max-w-full items-center gap-1 rounded-chip bg-surface px-1.5 py-px text-micro text-info shadow-hairline hover:bg-surface-hover hover:underline",
                            FOCUS_RING,
                          )}
                        >
                          <span
                            className={cx(
                              "size-1.5 shrink-0 rounded-full",
                              STATE_INFO[coOwner.state].dot,
                            )}
                          />
                          <span className="truncate">{nameOf(tree.nodes[coOwner.id], coOwner.title)}</span>
                        </button>
                      ))}
                    </div>
                  )}
                </li>
              );
            })}
          </ul>
        )}
      </InspectorSection>

      {/* Objectives */}
      <InspectorSection
        title={tr(
          locale,
          `目标（${feature.objective_rows.length}）`,
          `Objectives (${feature.objective_rows.length})`,
        )}
      >
        {feature.objective_rows.length === 0 ? (
          <p className="text-caption text-faint-foreground">
            {tr(locale, "未关联任何 backlog 目标。", "No backlog objectives linked.")}
          </p>
        ) : (
          <ul className="flex flex-col gap-1">
            {feature.objective_rows.map((objective) => (
              <li
                key={objective.id ?? objective.title ?? "obj"}
                className="flex min-w-0 items-baseline gap-2 text-caption"
              >
                <span className="shrink-0 font-mono text-micro text-faint-foreground">
                  {objectiveName(mission.id, objective.id)}
                </span>
                <span className="min-w-0 flex-1 text-foreground">
                  {objective.title ?? tr(locale, "未命名目标", "Untitled objective")}
                </span>
                {objective.status && (
                  <span className="shrink-0 rounded-chip bg-muted px-1.5 py-px text-micro text-muted-foreground">
                    {objective.status}
                  </span>
                )}
              </li>
            ))}
          </ul>
        )}
      </InspectorSection>

      {/* Owner & Session */}
      <InspectorSection title={tr(locale, "负责人", "Ownership")}>
        <div className="flex flex-col gap-1.5">
          {feature.unowned && (
            <span className="inline-flex w-fit items-center gap-1 rounded-chip bg-muted px-2 py-0.5 text-micro text-muted-foreground">
              <UserRoundX size={11} /> {tr(locale, "待认领（暂无在途任务）", "unowned (no task in flight)")}
            </span>
          )}
          <OwnerRow feature={feature} locale={locale} onOpenSession={onOpenSession} />
        </div>
      </InspectorSection>

      {/* Delivery & Verification Evidence */}
      <InspectorSection
        title={tr(
          locale,
          `交付证据（${feature.evidence.tasks_total} 个任务）`,
          `Evidence (${feature.evidence.tasks_total} tasks)`,
        )}
      >
        <dl className="grid grid-cols-[auto_1fr] gap-x-3 gap-y-1.5 text-caption">
          <dt className="text-faint-foreground">{tr(locale, "落地", "Landed")}</dt>
          <dd className="min-w-0 text-foreground">{landingText(feature, locale)}</dd>
          <dt className="text-faint-foreground">{tr(locale, "验证", "Verified")}</dt>
          <dd className="min-w-0 text-foreground">
            {verificationNote(feature, locale)}
            {newestVerification(feature)?.at_ms ? (
              <span className="text-faint-foreground">
                {" "}
                · {relativeTime(newestVerification(feature)?.at_ms)}
              </span>
            ) : null}
          </dd>
          <dt className="text-faint-foreground">{tr(locale, "部署", "Deployed")}</dt>
          <dd
            className="min-w-0 text-foreground"
            title={deployTitle(feature.evidence.deploy)}
          >
            {deployNote(feature, locale)}
          </dd>
          {newest && (
            <>
              <dt className="text-faint-foreground">{tr(locale, "评审", "Review")}</dt>
              <dd className="min-w-0 text-foreground">{reviewText(newest)}</dd>
            </>
          )}
        </dl>
      </InspectorSection>

      {/* Provenance Sources */}
      {feature.sources.length > 0 && (
        <InspectorSection
          title={tr(locale, `来源（${feature.sources.length}）`, `Provenance sources (${feature.sources.length})`)}
        >
          <div className="flex flex-wrap gap-1.5">
            {feature.sources.map((source) => (
              <SourcePill key={source.ref} source={source} />
            ))}
          </div>
        </InspectorSection>
      )}

      {/* Gaps */}
      {feature.gaps.length > 0 && (
        <InspectorSection title={tr(locale, `缺口（${feature.gaps.length}）`, `Gaps (${feature.gaps.length})`)}>
          <div className="flex flex-wrap gap-1.5">
            {feature.gaps.map((gap) => (
              <span
                key={gap.kind + gap.objectives.join(",")}
                title={gap.detail ?? undefined}
                className="rounded-chip bg-wait-tint px-2 py-0.5 text-micro text-warning"
              >
                {gapText(gap, mission.id, locale)}
              </span>
            ))}
          </div>
        </InspectorSection>
      )}

      {/* Read-only Dependency Truth & Purity */}
      {truthSummary &&
        (truthSummary.truthFindings.length > 0 || truthSummary.purityFindings.length > 0) && (
          <InspectorSection
            title={tr(
              locale,
              `依赖真相与纯度（${truthSummary.truthFindings.length + truthSummary.purityFindings.length}）`,
              `Dependency truth & purity (${truthSummary.truthFindings.length + truthSummary.purityFindings.length})`,
            )}
          >
            <ul className="flex flex-col gap-1.5 text-micro">
              {truthSummary.truthFindings.map((finding, idx) => (
                <li
                  key={`${finding.code}:${idx}`}
                  className="rounded-control border border-surface-border bg-page-canvas px-2.5 py-1.5"
                >
                  <div className="flex flex-wrap items-center gap-1.5">
                    <span
                      className={cx(
                        "rounded-chip px-1.5 py-px font-medium",
                        finding.severity === "error"
                          ? "bg-fail-tint text-destructive"
                          : finding.severity === "warn"
                            ? "bg-wait-tint text-warning"
                            : "bg-info-tint text-info",
                      )}
                    >
                      {finding.severity}
                    </span>
                    <span className="font-mono text-foreground">{finding.code}</span>
                    {finding.waived && (
                      <span className="text-faint-foreground">{tr(locale, "（已豁免）", "(waived)")}</span>
                    )}
                  </div>
                  {finding.fix && <p className="mt-1 text-muted-foreground">{finding.fix}</p>}
                  {finding.evidence.slice(0, 2).map((edge, edgeIdx) => (
                    <p key={edgeIdx} className="mt-0.5 truncate font-mono text-faint-foreground">
                      {edge.from}:{edge.line} → {edge.to}
                    </p>
                  ))}
                </li>
              ))}
              {truthSummary.purityFindings.map((finding, idx) => (
                <li
                  key={`${finding.code}:purity:${idx}`}
                  className="rounded-control border border-destructive/30 bg-fail-tint/40 px-2.5 py-1.5"
                >
                  <div className="flex items-center gap-1.5">
                    <span className="rounded-chip bg-fail-tint px-1.5 py-px font-medium text-destructive">
                      {finding.severity}
                    </span>
                    <span className="font-mono text-foreground">
                      {purityCodeLabel(finding.code)}
                    </span>
                  </div>
                  <p className="mt-1 text-muted-foreground">{finding.detail}</p>
                </li>
              ))}
            </ul>
          </InspectorSection>
        )}
    </div>
  );
}

function GroupDetailBody({
  node,
  mission,
  tree,
  fileIndex,
  relationIndex,
  locale,
  onSelectNode,
}: {
  node: MindMapTreeNode;
  mission: FeatureMission;
  tree: FeatureMindMapTree;
  fileIndex: FileIndex;
  relationIndex: RelationIndex;
  locale: FeatureLocale;
  onSelectNode: (nodeId: string) => void;
}) {
  const sharedEntries = Object.entries(fileIndex.sharedFiles);
  const nameOf = (id: string, fallback: string) => {
    const target = tree.nodes[id];
    return target ? nodeTitle(target, locale) : fallback;
  };
  return (
    <div className="flex flex-col gap-4">
      <InspectorSection title={tr(locale, "子树状态分布", "Subtree state breakdown")}>
        <div className="grid grid-cols-2 gap-1.5">
          {STATES.map((state) => (
            <div
              key={state}
              className="flex items-center justify-between rounded-control border border-surface-border bg-page-canvas px-2.5 py-1.5 text-caption"
            >
              <span className="inline-flex items-center gap-1.5 text-muted-foreground">
                <span className={cx("size-2 rounded-full", STATE_INFO[state].dot)} />
                {stateLabel(state, locale)}
              </span>
              <span className="tnum font-medium text-foreground">{node.stateCounts[state]}</span>
            </div>
          ))}
        </div>
      </InspectorSection>

      {node.nodeKind === "mission" && (
        <InspectorSection title={tr(locale, "图谱概览", "Graph summary")}>
          <dl className="grid grid-cols-[1fr_auto] gap-y-1 text-caption">
            <dt className="text-muted-foreground">{tr(locale, "能力", "Capabilities")}</dt>
            <dd className="tnum font-medium text-foreground">{mission.features.length}</dd>
            <dt className="text-muted-foreground">{tr(locale, "能力关联", "Typed feature links")}</dt>
            <dd className="tnum font-medium text-foreground">{relationIndex.total}</dd>
            <dt className="text-muted-foreground">{tr(locale, "已索引文件", "Indexed files")}</dt>
            <dd className="tnum font-medium text-foreground">{fileIndex.allFiles.length}</dd>
            <dt className="text-muted-foreground">
              {tr(locale, "多能力共享文件", "Shared multi-feature files")}
            </dt>
            <dd className="tnum font-medium text-foreground">{sharedEntries.length}</dd>
          </dl>
        </InspectorSection>
      )}

      {node.nodeKind === "mission" && sharedEntries.length > 0 && (
        <InspectorSection
          title={tr(locale, `共享文件（${sharedEntries.length}）`, `Shared files (${sharedEntries.length})`)}
          icon={<FileCode size={12} />}
        >
          <ul className="flex flex-col gap-1.5">
            {sharedEntries.slice(0, 12).map(([filePath, owners]) => (
              <li
                key={filePath}
                className="rounded-control border border-surface-border bg-page-canvas px-2.5 py-1.5"
              >
                <p className="truncate font-mono text-micro text-foreground" title={filePath}>
                  {filePath}
                </p>
                <div className="mt-1 flex flex-wrap gap-1">
                  {owners.map((owner) => (
                    <button
                      key={owner.id}
                      type="button"
                      onClick={() => onSelectNode(owner.id)}
                      className={cx(
                        "inline-flex items-center gap-1 rounded-chip bg-surface px-1.5 py-px text-micro text-info shadow-hairline hover:bg-surface-hover",
                        FOCUS_RING,
                      )}
                    >
                      <span className={cx("size-1.5 rounded-full", STATE_INFO[owner.state].dot)} />
                      {nameOf(owner.id, owner.title)}
                    </button>
                  ))}
                </div>
              </li>
            ))}
          </ul>
        </InspectorSection>
      )}

      <InspectorSection
        title={tr(locale, `直接分支（${node.children.length}）`, `Direct branches (${node.children.length})`)}
      >
        <div className="flex flex-col gap-1">
          {node.children.map((childId) => {
            const child = tree.nodes[childId];
            if (!child) return null;
            return (
              <button
                key={childId}
                type="button"
                onClick={() => onSelectNode(childId)}
                className={cx(
                  "flex items-center justify-between gap-2 rounded-control border border-surface-border bg-page-canvas px-2.5 py-1.5 text-left text-caption hover:bg-surface-hover",
                  FOCUS_RING,
                )}
              >
                <span className="flex min-w-0 items-center gap-1.5">
                  {child.feature && (
                    <span
                      className={cx("size-2 shrink-0 rounded-full", STATE_INFO[child.feature.state].dot)}
                    />
                  )}
                  <span className="truncate text-foreground">{nodeTitle(child, locale)}</span>
                </span>
                <span className="tnum shrink-0 text-micro text-muted-foreground">
                  {child.feature
                    ? stateLabel(child.feature.state, locale)
                    : `${child.totalFeatures}`}
                </span>
              </button>
            );
          })}
        </div>
      </InspectorSection>
    </div>
  );
}

function InspectorSection({
  title,
  icon,
  children,
}: {
  title: string;
  icon?: React.ReactNode;
  children: React.ReactNode;
}) {
  return (
    <section className="flex flex-col gap-1.5">
      <h3 className="flex items-center gap-1.5 text-micro font-medium uppercase tracking-[0.06em] text-faint-foreground">
        {icon}
        <span>{title}</span>
      </h3>
      {children}
    </section>
  );
}

function OwnerRow({
  feature,
  locale,
  onOpenSession,
}: {
  feature: Feature;
  locale: FeatureLocale;
  onOpenSession: (sessionId: string) => void;
}) {
  const owner = feature.owner;
  const last = feature.last_owner;
  const session = owner?.session_id ?? last?.session_id ?? null;
  const label =
    ownerText(owner) ??
    (last ? `${tr(locale, "最近负责人：", "last: ")}${ownerText(last) ?? ""}` : null);
  if (label === null) {
    return (
      <p className="text-caption text-faint-foreground">
        {tr(locale, "尚未分配任务。", "No task assigned yet.")}
      </p>
    );
  }
  return (
    <div className="flex flex-wrap items-center gap-2 text-caption text-muted-foreground">
      <span className="min-w-0 truncate text-foreground">{label}</span>
      {session && (
        <button
          type="button"
          onClick={() => onOpenSession(session)}
          className={cx(
            "inline-flex shrink-0 items-center gap-0.5 rounded-chip bg-info-tint px-2 py-0.5 text-micro font-medium text-info hover:underline",
            FOCUS_RING,
          )}
        >
          {tr(locale, "打开会话", "Open session")} <ArrowUpRight size={11} />
        </button>
      )}
    </div>
  );
}

function SourcePill({ source }: { source: FeatureSource }) {
  const label = sourceLabel(source);
  const title = source.title ?? source.ref;
  if (isExternal(source) && source.url) {
    return (
      <a
        href={source.url}
        target="_blank"
        rel="noreferrer"
        title={title}
        className="inline-flex max-w-full items-center gap-1 truncate rounded-chip bg-surface-selected px-2 py-0.5 text-micro text-info hover:underline"
      >
        {label} <ExternalLink size={10} className="shrink-0" />
      </a>
    );
  }
  return (
    <span
      title={title}
      className={cx(
        "max-w-full truncate rounded-chip px-2 py-0.5 text-micro",
        source.linked
          ? "bg-surface-selected text-muted-foreground"
          : "bg-muted text-faint-foreground",
      )}
    >
      {label}
      {source.native && !source.linked ? " (missing)" : ""}
    </span>
  );
}

function newestTask(feature: Feature): FeatureTask | null {
  let newest: FeatureTask | null = null;
  for (const task of feature.evidence.tasks) {
    if (newest === null || (task.updated_at_ms ?? 0) > (newest.updated_at_ms ?? 0)) {
      newest = task;
    }
  }
  return newest;
}

function newestLanding(feature: Feature): FeatureLanding | null {
  let newest: FeatureLanding | null = null;
  for (const landing of feature.evidence.landings) {
    if (newest === null || (landing.at_ms ?? 0) > (newest.at_ms ?? 0)) {
      newest = landing;
    }
  }
  return newest;
}

function landingText(feature: Feature, locale: FeatureLocale): string {
  const landing = newestLanding(feature);
  if (landing === null) return locale === "zh" ? "尚未落地" : "not landed";
  return landingLabel(landing, landing.at_ms ? relativeTime(landing.at_ms) : "", locale);
}

function reviewText(task: FeatureTask): string {
  const gate = task.review.last_gate;
  if (task.review.sent_back) return "sent back";
  if (task.review.accepted) {
    return gate ? `gate ${gate.verdict}` : `accepted at revision ${task.revisions}`;
  }
  if (gate) return `${gate.verdict}${gate.reason ? `: ${gate.reason}` : ""}`;
  return task.state;
}

function deployTitle(deploy: FeatureDeploy | null): string | undefined {
  if (!deploy) return undefined;
  return [
    deploy.head ? `head ${deploy.head}` : null,
    deploy.by ? `by ${deploy.by}` : null,
    deploy.at_ms ? clockTime(deploy.at_ms) : null,
    deploy.reason || null,
  ]
    .filter(Boolean)
    .join("\n");
}

/** A tree node's display title (localized capability, state or range label). */
function nodeTitle(node: MindMapTreeNode, locale: FeatureLocale): string {
  return mindMapNodeTitle(node, locale);
}
