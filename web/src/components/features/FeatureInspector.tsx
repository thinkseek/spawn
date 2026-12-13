import {
  ArrowLeft,
  ArrowRight,
  ArrowUpRight,
  ChevronRight,
  Crosshair,
  ExternalLink,
  FileCode,
  GitBranch,
  Link2,
  MessageSquareText,
  OctagonAlert,
  ShieldAlert,
  ShieldCheck,
  UserRoundX,
  X,
} from "lucide-react";
import type { ReactNode } from "react";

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
  FEATURE_TRUTH_KINDS,
  TRUTH_INFO,
  blockerText,
  deployNote,
  featureKindLabel,
  featureSummary,
  featureTitle,
  featureTruthBlurb,
  featureTruthLabel,
  missionText,
  gapText,
  isExternal,
  landingLabel,
  newestVerification,
  objectiveName,
  ownerText,
  relationLabel,
  sourceLabel,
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
import { openMasterWithContext } from "../../masterContext";
import {
  RELATION_META,
  getSharedCoOwners,
  isHierarchyRedundantRelation,
  mindMapNodeTitle,
} from "../../featuresGraph";
import {
  baselineTtlLabel,
  evidenceGapLabel,
  evidenceGapNextStep,
  humanizeTruthReason,
} from "../../featureStatusVisual";
import { AdtContractCard, FOCUS_RING, StartTruncatedPath, cx, tr, useLocale } from "../ui";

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

/** Detail side-panel for the selected node (feature, branch cluster, or
 * mission root). What decides the next step comes first: blocker, owner and
 * session, delivery status, gaps; then links, hierarchy, objectives, files
 * (folded past five), sources, and the dependency truth (folded). Empty
 * sections are not drawn. */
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
  const feature = node.feature;
  const truthSummary = feature ? featureTruthSummaryFor(truth, feature.id) : null;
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
                <SingleTruthBadge feature={node.feature} locale={locale} />
                {node.feature.kind !== "capability" && (
                  <span
                    title={node.feature.kind}
                    className="rounded-chip bg-muted px-1.5 py-px text-micro text-muted-foreground"
                  >
                    {featureKindLabel(node.feature.kind, locale)}
                  </span>
                )}
                {truthSummary && truthSummary.status !== "clean" && (
                  <span
                    className={cx(
                      "rounded-chip px-1.5 py-px text-micro font-medium",
                      truthSummary.status === "error" ? "bg-fail-tint text-destructive" : "bg-wait-tint text-warning",
                    )}
                  >
                    {tr(
                      locale,
                      `${truthIssueCount(truthSummary)} 个依赖问题`,
                      `${truthIssueCount(truthSummary)} dependency issue${truthIssueCount(truthSummary) === 1 ? "" : "s"}`,
                    )}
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
        </div>
        {feature && (
          <button
            type="button"
            onClick={() =>
              openMasterWithContext({
                kind: "feature",
                id: feature.id,
                title: feature.title,
              })
            }
            title={tr(
              locale,
              "带着这个功能的上下文问主控",
              "Ask Master about this feature",
            )}
            className={cx(
              "inline-flex h-7 shrink-0 items-center gap-1.5 rounded-control px-2 text-caption font-medium text-muted-foreground hover:bg-surface-hover hover:text-foreground",
              FOCUS_RING,
            )}
          >
            <MessageSquareText size={13} aria-hidden="true" />
            {tr(locale, "问主控", "Ask Master")}
          </button>
        )}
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
          <GroupDetailBody mission={mission} node={node} tree={tree} locale={locale} onSelectNode={onSelectNode} />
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
  const outgoing = (relationIndex.outgoing[feature.id] ?? []).filter(
    (rel) => !isHierarchyRedundantRelation(tree, feature.id, rel),
  );
  const incoming = (relationIndex.incoming[feature.id] ?? []).filter(
    (rel) => !isHierarchyRedundantRelation(tree, rel.source, { kind: rel.kind, target: feature.id }),
  );
  const newest = newestTask(feature);
  const parentNode = feature.parent ? tree.nodes[feature.parent] : null;
  const childIds = tree.nodes[feature.id]?.children ?? [];
  const summary = featureSummary(feature, locale);
  const nameOf = (node: { title: string; feature: Feature | null } | undefined, fallback: string) =>
    node?.feature ? featureTitle(node.feature, locale) : (node?.title ?? fallback);
  const verifiedAt = newestVerification(feature)?.at_ms ?? null;
  const truthCount = truthSummary ? truthSummary.truthFindings.length + truthSummary.purityFindings.length : 0;
  const intentById = new Map(mission.intent.map((clause) => [clause.id, clause]));

  return (
    <div className="flex flex-col gap-4">
      {summary && <p className="text-label text-muted-foreground">{summary}</p>}

      {feature.blocked && (
        <div className="flex items-start gap-2 rounded-control border border-destructive/30 bg-fail-tint px-3 py-2 text-caption text-destructive">
          <OctagonAlert size={14} className="mt-0.5 shrink-0" />
          <span className="min-w-0">{blockerText(feature.blocked, locale)}</span>
        </div>
      )}

      <InspectorSection title={tr(locale, "负责人", "Owner")}>
        <div className="flex flex-col gap-1.5">
          {feature.unowned && (
            <span className="inline-flex w-fit items-center gap-1 rounded-chip bg-muted px-2 py-0.5 text-micro text-muted-foreground">
              <UserRoundX size={11} /> {tr(locale, "待认领（暂无在途任务）", "Unowned (no task in flight)")}
            </span>
          )}
          <OwnerRow feature={feature} locale={locale} onOpenSession={onOpenSession} />
        </div>
      </InspectorSection>

      {/* One delivery story: implemented (landed), verified and live are
          independent evidence (live does not imply verified). */}
      <InspectorSection
        title={tr(
          locale,
          `交付状态 · ${feature.evidence.tasks_total} 个任务`,
          `Delivery status · ${feature.evidence.tasks_total} task${feature.evidence.tasks_total === 1 ? "" : "s"}`,
        )}
      >
        <dl className="grid grid-cols-[auto_1fr] gap-x-3 gap-y-1.5 text-caption">
          <DeliveryRow
            on={feature.implemented}
            dotClass={feature.implemented ? "bg-info" : "bg-surface-border"}
            label={tr(locale, "落地", "Landed")}
          >
            {landingText(feature, locale)}
          </DeliveryRow>
          <DeliveryRow
            on={feature.verified}
            dotClass={feature.verified ? "bg-ok-mark" : "bg-surface-border"}
            label={tr(locale, "验证", "Verified")}
          >
            {verificationNote(feature, locale)}
            {verifiedAt ? <span className="text-faint-foreground"> · {relativeTime(verifiedAt, locale)}</span> : null}
          </DeliveryRow>
          <DeliveryRow
            on={feature.live}
            dotClass={
              feature.single_truth.kind === "unverified_live_drift"
                ? TRUTH_INFO.unverified_live_drift.dot
                : feature.live
                  ? TRUTH_INFO.live.dot
                  : "bg-surface-border"
            }
            label={tr(locale, "上线", "Live")}
            title={deployTitle(feature.evidence.deploy)}
          >
            {deployNote(feature, locale)}
            {feature.single_truth.kind === "unverified_live_drift" && (
              <span className="ml-1.5 text-destructive">
                ({tr(locale, "未验漂移", "unverified drift")})
              </span>
            )}
          </DeliveryRow>
          {newest && (
            <>
              <dt className="pl-3.5 text-faint-foreground">{tr(locale, "评审", "Review")}</dt>
              <dd className="min-w-0 text-foreground">{reviewText(newest, locale)}</dd>
            </>
          )}
        </dl>
      </InspectorSection>

      <SingleTruthPanel feature={feature} mission={mission} locale={locale} onSelectNode={onSelectNode} />

      {feature.derives_from.length > 0 && (
        <InspectorSection
          title={tr(locale, "根意图（Rule ①）", "Root intent (Rule ①)")}
          icon={<Crosshair size={12} />}
        >
          <ul className="flex flex-col gap-1">
            {feature.derives_from.map((clauseId) => {
              const clause = intentById.get(clauseId);
              const detail = clause
                ? [
                    clause.examples.length > 0
                      ? `${tr(locale, "示例", "Examples")}: ${clause.examples.join("; ")}`
                      : "",
                    clause.counterexamples.length > 0
                      ? `${tr(locale, "反例", "Counterexamples")}: ${clause.counterexamples.join("; ")}`
                      : "",
                  ]
                    .filter(Boolean)
                    .join("\n")
                : undefined;
              return (
                <li
                  key={clauseId}
                  title={detail || undefined}
                  className="flex min-w-0 items-baseline gap-2 rounded-control border border-surface-border bg-page-canvas px-2.5 py-1.5"
                >
                  <span className="shrink-0 rounded-chip bg-muted px-1.5 py-px font-mono text-micro text-muted-foreground">
                    {clauseId}
                  </span>
                  <span className="min-w-0 flex-1 text-caption text-foreground">
                    {clause?.statement ??
                      tr(locale, "未在注册表中声明此意图", "this intent is not declared in the registry")}
                  </span>
                </li>
              );
            })}
          </ul>
        </InspectorSection>
      )}

      {feature.gaps.length > 0 && (
        <InspectorSection title={tr(locale, `待补缺口（${feature.gaps.length}）`, `Gaps (${feature.gaps.length})`)}>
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

      {(outgoing.length > 0 || incoming.length > 0) && (
        <InspectorSection
          title={tr(locale, `能力关联（${outgoing.length + incoming.length}）`, `Links (${outgoing.length + incoming.length})`)}
          icon={<Link2 size={12} />}
        >
          <div className="flex flex-col gap-1">
            {outgoing.map((rel) => (
              <RelationRow
                key={`out:${rel.kind}:${rel.target}`}
                direction="out"
                badgeClass={RELATION_META[rel.kind].badgeClass}
                label={relationLabel(rel.kind, locale)}
                target={rel.targetFeature}
                fallback={rel.target}
                note={rel.label}
                locale={locale}
                onSelect={() => onSelectNode(rel.target)}
              />
            ))}
            {incoming.map((rel) => (
              <RelationRow
                key={`in:${rel.kind}:${rel.source}`}
                direction="in"
                badgeClass={RELATION_META[rel.kind].badgeClass}
                label={relationLabel(rel.kind, locale, true)}
                target={rel.sourceFeature}
                fallback={rel.source}
                note={null}
                locale={locale}
                onSelect={() => onSelectNode(rel.source)}
              />
            ))}
          </div>
        </InspectorSection>
      )}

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
                        <span className={cx("size-1.5 rounded-full", TRUTH_INFO[child.feature.single_truth.kind].dot)} />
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
                  <span key={tag} className="rounded-chip bg-muted px-1.5 py-px font-mono text-micro text-muted-foreground">
                    #{tag}
                  </span>
                ))}
              </div>
            )}
          </div>
        </InspectorSection>
      )}

      {feature.objective_rows.length > 0 && (
        <InspectorSection
          title={tr(locale, `目标（${feature.objective_rows.length}）`, `Objectives (${feature.objective_rows.length})`)}
        >
          <ul className="flex flex-col gap-1">
            {feature.objective_rows.map((objective) => (
              <li key={objective.id ?? objective.title ?? "obj"} className="min-w-0 text-caption">
                <div className="flex min-w-0 items-baseline gap-2">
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
                </div>
                <AdtContractCard contract={objective.adt_contract} />
              </li>
            ))}
          </ul>
        </InspectorSection>
      )}

      {feature.files.length > 0 && (
        <FoldSection
          title={tr(locale, `关联文件（${feature.files.length}）`, `Files (${feature.files.length})`)}
          icon={<FileCode size={12} />}
          defaultOpen={feature.files.length <= 5}
        >
          <ul className="flex flex-col gap-1.5">
            {feature.files.map((filePath) => {
              const coOwners = getSharedCoOwners(fileIndex, filePath, feature.id);
              const isShared = coOwners.length > 0;
              return (
                <li
                  key={filePath}
                  className={cx(
                    "rounded-control border px-2.5 py-1.5",
                    isShared ? "border-info/30 bg-info-tint/35" : "border-surface-border bg-page-canvas",
                  )}
                >
                  <StartTruncatedPath path={filePath} className="font-mono text-micro text-foreground" />
                  {isShared && (
                    <div className="mt-1.5 flex flex-wrap items-center gap-1">
                      <span className="text-micro text-faint-foreground">{tr(locale, "同时属于：", "Also in:")}</span>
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
                          <span className={cx("size-1.5 shrink-0 rounded-full", TRUTH_INFO[coOwner.single_truth.kind].dot)} />
                          <span className="truncate">{nameOf(tree.nodes[coOwner.id], coOwner.title)}</span>
                        </button>
                      ))}
                    </div>
                  )}
                </li>
              );
            })}
          </ul>
        </FoldSection>
      )}

      {feature.sources.length > 0 && (
        <InspectorSection title={tr(locale, `来源（${feature.sources.length}）`, `Sources (${feature.sources.length})`)}>
          <div className="flex flex-wrap gap-1.5">
            {feature.sources.map((source) => (
              <SourcePill key={source.ref} source={source} locale={locale} />
            ))}
          </div>
        </InspectorSection>
      )}

      {truthSummary && truthCount > 0 && (
        <FoldSection
          title={tr(locale, `依赖真相与纯度（${truthCount}）`, `Dependency truth & purity (${truthCount})`)}
          defaultOpen={false}
          trailing={
            <a href="#/features/coverage" className={cx("rounded-chip text-micro normal-case tracking-normal text-info hover:underline", FOCUS_RING)}>
              {tr(locale, "文件覆盖 ↗", "Coverage ↗")}
            </a>
          }
        >
          <ul className="flex flex-col gap-1.5 text-micro">
            {truthSummary.truthFindings.map((finding, idx) => (
              <li key={`${finding.code}:${idx}`} className="rounded-control border border-surface-border bg-page-canvas px-2.5 py-1.5">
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
                  {finding.waived && <span className="text-faint-foreground">{tr(locale, "（已豁免）", "(waived)")}</span>}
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
              <li key={`${finding.code}:purity:${idx}`} className="rounded-control border border-destructive/30 bg-fail-tint/40 px-2.5 py-1.5">
                <div className="flex items-center gap-1.5">
                  <span className="rounded-chip bg-fail-tint px-1.5 py-px font-medium text-destructive">{finding.severity}</span>
                  <span className="font-mono text-foreground">{purityCodeLabel(finding.code)}</span>
                </div>
                <p className="mt-1 text-muted-foreground">{finding.detail}</p>
              </li>
            ))}
          </ul>
        </FoldSection>
      )}
    </div>
  );
}

/** Canonical single-truth badge (the one primary state on every node). */
function SingleTruthBadge({
  feature,
  locale,
}: {
  feature: Feature;
  locale: FeatureLocale;
}) {
  const truth = feature.single_truth;
  const info = TRUTH_INFO[truth.kind];
  return (
    <span
      data-single-truth-badge={truth.kind}
      title={featureTruthBlurb(truth.kind, locale)}
      className={cx(
        "inline-flex items-center gap-1 rounded-chip px-1.5 py-px text-micro font-medium ring-1 ring-inset",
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

/** Deploy version, task-line baseline (with TTL state), verification source
 *  and per-feature runtime observation kept apart. A missing or expired
 *  runtime observation reads unknown, never "failed". */
function ReleaseEvidenceGrid({
  feature,
  locale,
}: {
  feature: Feature;
  locale: FeatureLocale;
}) {
  const ev = feature.release_evidence;
  const deploy = ev.deploy;
  const baseline = ev.baseline;
  const runtime = ev.runtime;
  const at = (ms: number | null | undefined) => (ms ? relativeTime(ms, locale) : "");
  const baselineWhen = at(baseline?.issued_at_ms ?? baseline?.at_ms);
  const runtimeTarget =
    runtime.target_kind && runtime.target
      ? `${runtime.target_kind}:${runtime.target}`
      : runtime.scenario ?? "";
  const runtimeWhen = at(runtime.at_ms);
  return (
    <dl
      data-release-evidence="true"
      className="grid grid-cols-[auto_1fr] gap-x-2.5 gap-y-1 border-t border-surface-border pt-1.5 font-mono text-micro"
    >
      <dt className="text-faint-foreground">{tr(locale, "部署版本", "Deploy")}</dt>
      <dd className="min-w-0 truncate text-foreground" title={deploy?.head ?? undefined}>
        {deploy
          ? `#${deploy.event ?? "?"} · ${(deploy.head ?? "").slice(0, 12)}${at(deploy.at_ms) ? ` · ${at(deploy.at_ms)}` : ""}`
          : tr(locale, "无部署记录", "no deploy record")}
      </dd>
      <dt className="text-faint-foreground">{tr(locale, "任务线基线", "Baseline")}</dt>
      <dd
        data-baseline-ttl={baseline?.ttl_state ?? undefined}
        className={cx(
          "min-w-0 truncate",
          baseline?.ttl_state === "expired" || baseline?.ttl_state === "missing_timestamp"
            ? "text-warning"
            : "text-foreground",
        )}
        title={baseline?.stale_reason ?? baseline?.commit}
      >
        {baseline
          ? `${baseline.commit.slice(0, 12)} · ${baselineTtlLabel(baseline, locale)}${baselineWhen ? ` · ${baselineWhen}` : ""}`
          : tr(locale, "无基线", "no baseline")}
      </dd>
      <dt className="text-faint-foreground">{tr(locale, "验证状态", "Verification")}</dt>
      <dd className="min-w-0 truncate text-foreground">
        {featureTruthLabel(feature.single_truth.kind, locale)}
        {ev.verification.source !== "none" ? ` · ${ev.verification.source}` : ""}
      </dd>
      <dt className="text-faint-foreground">{tr(locale, "运行观测", "Runtime")}</dt>
      <dd
        data-runtime-state={runtime.state}
        data-runtime-source={runtime.source}
        className={cx(
          "min-w-0 truncate",
          runtime.state === "red"
            ? "text-destructive"
            : runtime.state === "healthy"
              ? "text-success"
              : "text-faint-foreground",
        )}
        title={runtime.detail ?? (runtimeTarget || undefined)}
      >
        {runtime.state === "unknown"
          ? runtime.stale
            ? tr(
                locale,
                `未知（观测已过期${runtimeWhen ? ` · ${runtimeWhen}` : ""}）`,
                `unknown (observation expired${runtimeWhen ? ` · ${runtimeWhen}` : ""})`,
              )
            : tr(locale, "未知（无在线观测）", "unknown (no online observation)")
          : runtime.state === "red"
            ? tr(
                locale,
                `异常${runtimeTarget ? ` · ${runtimeTarget}` : ""}${runtime.failures?.length ? `（${runtime.failures.length} 项失败）` : runtime.detail ? `（${runtime.detail}）` : ""}${runtimeWhen ? ` · ${runtimeWhen}` : ""}`,
                `red${runtimeTarget ? ` · ${runtimeTarget}` : ""}${runtime.failures?.length ? ` (${runtime.failures.length} failures)` : runtime.detail ? ` (${runtime.detail})` : ""}${runtimeWhen ? ` · ${runtimeWhen}` : ""}`,
              )
            : tr(
                locale,
                `正常${runtimeTarget ? ` · ${runtimeTarget}` : ""}${runtime.source !== "none" ? ` · ${runtime.source}` : ""}${runtimeWhen ? ` · ${runtimeWhen}` : ""}`,
                `healthy${runtimeTarget ? ` · ${runtimeTarget}` : ""}${runtime.source !== "none" ? ` · ${runtime.source}` : ""}${runtimeWhen ? ` · ${runtimeWhen}` : ""}`,
              )}
      </dd>
    </dl>
  );
}

/** Canonical cryptographic Single-Truth verification panel. */
function SingleTruthPanel({
  feature,
  mission,
  locale,
  onSelectNode,
}: {
  feature: Feature;
  mission: FeatureMission;
  locale: FeatureLocale;
  onSelectNode: (nodeId: string) => void;
}) {
  const truth = feature.single_truth;
  const rootProof = mission.graph.single_truth_root_proof_hash;
  return (
    <InspectorSection
      title={tr(locale, "单一真值验证", "Single-Truth Verification")}
      icon={truth.kind === "unverified_live_drift" ? <ShieldAlert size={12} className="text-destructive" /> : <ShieldCheck size={12} />}
    >
      <div
        data-single-truth-panel={truth.kind}
        className={cx(
          "flex flex-col gap-2 rounded-control border px-2.5 py-2 text-caption",
          truth.kind === "unverified_live_drift"
            ? "border-destructive/35 bg-fail-tint"
            : "border-surface-border bg-page-canvas",
        )}
      >
        <div className="flex flex-wrap items-center gap-2">
          <SingleTruthBadge feature={feature} locale={locale} />
          {truth.kind === "live" && (
            <span className="tnum font-mono text-micro text-success">
              deploy #{truth.deploy_event}
            </span>
          )}
          {truth.kind === "unverified_live_drift" && truth.deploy_event > 0 && (
            <span className="tnum font-mono text-micro text-warning">
              deploy #{truth.deploy_event}
            </span>
          )}
        </div>

        <ReleaseEvidenceGrid feature={feature} locale={locale} />

        {(truth.kind === "verified" || truth.kind === "live") && (
          <dl className="grid grid-cols-[auto_1fr] gap-x-2.5 gap-y-1 font-mono text-micro">
            <dt className="text-faint-foreground">{tr(locale, "提交", "Commit")}</dt>
            <dd className="min-w-0 truncate text-foreground" title={truth.commit}>
              {truth.commit}
            </dd>
            <dt className="text-faint-foreground">{tr(locale, "证明哈希", "Proof hash")}</dt>
            <dd className="min-w-0 truncate text-foreground" title={truth.proof_hash}>
              {truth.proof_hash}
            </dd>
            {rootProof && (
              <>
                <dt className="text-faint-foreground">{tr(locale, "任务根证明", "Mission root")}</dt>
                <dd className="min-w-0 truncate text-success" title={rootProof}>
                  {rootProof}
                </dd>
              </>
            )}
          </dl>
        )}

        {truth.kind === "verified" && (
          <p className="text-micro text-muted-foreground">
            {tr(
              locale,
              "链式证明已通过验证，等待与生产部署锚点对齐。",
              "Cryptographic chain proof verified; awaiting matching live deploy anchor.",
            )}
          </p>
        )}

        {truth.kind === "unverified_live_drift" && (
          <div data-drift-warning="true" className="flex flex-col gap-1 text-micro text-destructive">
            <p className="font-medium text-warning">
              {tr(
                locale,
                "缺证：生产运行态声称包含该能力，但没有有效密码学证明（不得标为已上线；这不等于运行故障）。",
                "Missing evidence: the live deployment claims this feature without a cryptographic proof (never Live; this is not a runtime failure).",
              )}
            </p>
            <p className="text-foreground">{humanizeTruthReason(truth.reason, locale)}</p>
          </div>
        )}

        {truth.kind === "unproven" && (
          <div className="flex flex-col gap-1.5 text-micro">
            {truth.cause && (
              <p className="font-medium text-warning" data-evidence-gap={truth.cause}>
                {tr(locale, "缺证原因：", "Missing evidence: ")}
                {evidenceGapLabel(truth.cause, locale)}
              </p>
            )}
            <p className="text-muted-foreground">{humanizeTruthReason(truth.reason, locale)}</p>
            {truth.cause && (
              <p className="text-foreground" data-evidence-next-step="true">
                {tr(locale, "下一步：", "Next: ")}
                {evidenceGapNextStep(truth.cause, locale, truth.next_step)}
              </p>
            )}
            {truth.missing_children && truth.missing_children.length > 0 && (
              <div className="flex flex-wrap items-center gap-1">
                <span className="text-faint-foreground">{tr(locale, "未验子项：", "Missing children:")}</span>
                {truth.missing_children.map((cid) => (
                  <button
                    key={`miss:${cid}`}
                    type="button"
                    onClick={() => onSelectNode(cid)}
                    className={cx(
                      "rounded-chip bg-wait-tint px-1.5 py-px font-mono text-micro text-warning hover:underline",
                      FOCUS_RING,
                    )}
                  >
                    {cid}
                  </button>
                ))}
              </div>
            )}
            {truth.unverified_dependencies && truth.unverified_dependencies.length > 0 && (
              <div className="flex flex-wrap items-center gap-1">
                <span className="text-faint-foreground">{tr(locale, "未验依赖：", "Unverified deps:")}</span>
                {truth.unverified_dependencies.map((dep) => (
                  <button
                    key={`dep:${dep}`}
                    type="button"
                    onClick={() => onSelectNode(dep)}
                    className={cx(
                      "rounded-chip bg-wait-tint px-1.5 py-px font-mono text-micro text-warning hover:underline",
                      FOCUS_RING,
                    )}
                  >
                    {dep}
                  </button>
                ))}
              </div>
            )}
          </div>
        )}

        {truth.kind === "undefined" && (
          <p className="text-micro text-muted-foreground">{featureTruthBlurb("undefined", locale)}</p>
        )}
      </div>
    </InspectorSection>
  );
}

/** A delivery fact: its dot lit when the evidence holds. */
function DeliveryRow({
  on,
  dotClass,
  label,
  title,
  children,
}: {
  on: boolean;
  dotClass: string;
  label: string;
  title?: string;
  children: ReactNode;
}) {
  return (
    <>
      <dt className="inline-flex items-center gap-1.5 text-faint-foreground">
        <span className={cx("size-1.5 rounded-full", dotClass)} />
        {label}
      </dt>
      <dd className={cx("min-w-0", on ? "text-foreground" : "text-muted-foreground")} title={title}>
        {children}
      </dd>
    </>
  );
}

function RelationRow({
  direction,
  badgeClass,
  label,
  target,
  fallback,
  note,
  locale,
  onSelect,
}: {
  direction: "in" | "out";
  badgeClass: string;
  label: string;
  target: Feature | null | undefined;
  fallback: string;
  note: string | null | undefined;
  locale: FeatureLocale;
  onSelect: () => void;
}) {
  return (
    <button
      type="button"
      onClick={onSelect}
      className={cx(
        "flex w-full items-center gap-2 rounded-control border border-surface-border bg-page-canvas px-2.5 py-1.5 text-left transition-colors hover:bg-surface-hover",
        FOCUS_RING,
      )}
    >
      {direction === "out" ? (
        <ArrowRight size={11} className="shrink-0 text-faint-foreground" />
      ) : (
        <ArrowLeft size={11} className="shrink-0 text-faint-foreground" />
      )}
      <span className={cx("shrink-0 rounded-chip px-1.5 py-px text-micro font-medium", badgeClass)}>{label}</span>
      <span className="min-w-0 flex-1 truncate text-caption text-foreground">
        {target ? featureTitle(target, locale) : fallback}
      </span>
      {target && (
        <span
          title={featureTruthLabel(target.single_truth.kind, locale)}
          className={cx("size-2 shrink-0 rounded-full", TRUTH_INFO[target.single_truth.kind].dot)}
        />
      )}
      {note && <span className="hidden max-w-[110px] truncate text-micro text-faint-foreground sm:inline">{note}</span>}
    </button>
  );
}

function GroupDetailBody({
  mission,
  node,
  tree,
  locale,
  onSelectNode,
}: {
  mission: FeatureMission;
  node: MindMapTreeNode;
  tree: FeatureMindMapTree;
  locale: FeatureLocale;
  onSelectNode: (nodeId: string) => void;
}) {
  const counts = node.nodeKind === "mission" ? mission.graph.single_truth_counts : node.truthCounts;
  const rootProof = node.nodeKind === "mission" ? mission.graph.single_truth_root_proof_hash : null;
  return (
    <div className="flex flex-col gap-4">
      <InspectorSection title={tr(locale, "单一真值分布", "By single truth")}>
        <div className="grid grid-cols-2 gap-1.5">
          {FEATURE_TRUTH_KINDS.map((kind) => (
            <div
              key={kind}
              className={cx(
                "flex items-center justify-between rounded-control border px-2.5 py-1.5 text-caption",
                kind === "unverified_live_drift" && counts[kind] > 0
                  ? "border-destructive/35 bg-fail-tint"
                  : "border-surface-border bg-page-canvas",
              )}
            >
              <span
                className={cx(
                  "inline-flex items-center gap-1.5",
                  kind === "unverified_live_drift" && counts[kind] > 0
                    ? "font-medium text-destructive"
                    : "text-muted-foreground",
                )}
              >
                <span className={cx("size-2 rounded-full", TRUTH_INFO[kind].dot)} />
                {featureTruthLabel(kind, locale)}
              </span>
              <span className="tnum font-medium text-foreground">{counts[kind]}</span>
            </div>
          ))}
        </div>
        {rootProof && (
          <p className="mt-1 truncate rounded-control border border-surface-border bg-page-canvas px-2.5 py-1.5 font-mono text-micro text-success" title={rootProof}>
            {tr(locale, "任务根证明：", "Root proof: ")}
            {rootProof}
          </p>
        )}
      </InspectorSection>

      <InspectorSection
        title={tr(locale, `分支（${node.children.length}）`, `Branches (${node.children.length})`)}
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
                      className={cx("size-2 shrink-0 rounded-full", TRUTH_INFO[child.feature.single_truth.kind].dot)}
                    />
                  )}
                  <span className="truncate text-foreground">{nodeTitle(child, locale)}</span>
                </span>
                <span className="tnum shrink-0 text-micro text-muted-foreground">
                  {child.feature
                    ? featureTruthLabel(child.feature.single_truth.kind, locale)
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

/** A section folded behind its title (long or secondary content). */
function FoldSection({
  title,
  icon,
  trailing,
  defaultOpen,
  children,
}: {
  title: string;
  icon?: ReactNode;
  trailing?: ReactNode;
  defaultOpen: boolean;
  children: ReactNode;
}) {
  return (
    <details open={defaultOpen} className="group flex flex-col gap-1.5">
      <summary className="flex cursor-pointer list-none items-center gap-1.5 text-micro font-medium uppercase tracking-[0.06em] text-faint-foreground select-none hover:text-muted-foreground [&::-webkit-details-marker]:hidden">
        <ChevronRight size={12} aria-hidden="true" className="transition-transform group-open:rotate-90" />
        {icon}
        <span>{title}</span>
        {trailing && <span className="ml-auto">{trailing}</span>}
      </summary>
      <div className="mt-1.5">{children}</div>
    </details>
  );
}

function InspectorSection({
  title,
  icon,
  children,
}: {
  title: string;
  icon?: ReactNode;
  children: ReactNode;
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
    (last ? `${tr(locale, "最近负责人：", "Last: ")}${ownerText(last) ?? ""}` : null);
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

function SourcePill({ source, locale }: { source: FeatureSource; locale: FeatureLocale }) {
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
      {source.native && !source.linked ? tr(locale, "（缺失）", " (missing)") : ""}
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
  return landingLabel(landing, landing.at_ms ? relativeTime(landing.at_ms, locale) : "", locale);
}

function reviewText(task: FeatureTask, locale: FeatureLocale): string {
  const gate = task.review.last_gate;
  if (task.review.sent_back) return tr(locale, "已打回", "sent back");
  if (task.review.accepted) {
    return gate
      ? tr(locale, `门禁 ${gate.verdict}`, `gate ${gate.verdict}`)
      : tr(locale, `第 ${task.revisions} 版通过`, `accepted at revision ${task.revisions}`);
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

/** Errors and warnings the dependency truth found for one capability. */
function truthIssueCount(summary: NonNullable<ReturnType<typeof featureTruthSummaryFor>>): number {
  return summary.truthErrors + summary.purityErrors + summary.truthWarnings + summary.purityWarnings;
}
