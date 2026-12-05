import {
  ArrowLeft,
  ArrowRight,
  ArrowUpRight,
  ChevronRight,
  ExternalLink,
  FileCode,
  GitBranch,
  Link2,
  OctagonAlert,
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
import {
  RELATION_META,
  getSharedCoOwners,
  isHierarchyRedundantRelation,
  mindMapNodeTitle,
} from "../../featuresGraph";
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
                {node.feature.kind !== "capability" && (
                  <span
                    title={node.feature.kind}
                    className="rounded-chip bg-muted px-1.5 py-px text-micro text-muted-foreground"
                  >
                    {featureKindLabel(node.feature.kind, locale)}
                  </span>
                )}
                {node.feature.live && !node.feature.verified && (
                  <span className="rounded-chip bg-wait-tint px-1.5 py-px text-micro text-warning">
                    {tr(locale, "已上线但未验证", "Live, not verified")}
                  </span>
                )}
                {node.feature.chain_proof && (
                  <span
                    className={cx(
                      "inline-flex items-center gap-1 rounded-chip px-1.5 py-px text-micro font-medium",
                      node.feature.chain_proof.kind === "verified"
                        ? "bg-ok-tint text-success"
                        : "bg-wait-tint text-warning",
                    )}
                    title={node.feature.chain_proof.proof_hash ?? node.feature.chain_proof.reason ?? undefined}
                  >
                    <ShieldCheck size={10} />
                    {node.feature.chain_proof.kind === "verified"
                      ? tr(locale, "链式已验", "Chain verified")
                      : tr(locale, "待链式验证", "Chain pending")}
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
          <GroupDetailBody node={node} tree={tree} locale={locale} onSelectNode={onSelectNode} />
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
          <DeliveryRow on={feature.implemented} state="implemented" label={tr(locale, "落地", "Landed")}>
            {landingText(feature, locale)}
          </DeliveryRow>
          <DeliveryRow on={feature.verified} state="verified" label={tr(locale, "验证", "Verified")}>
            {verificationNote(feature, locale)}
            {verifiedAt ? <span className="text-faint-foreground"> · {relativeTime(verifiedAt, locale)}</span> : null}
          </DeliveryRow>
          <DeliveryRow
            on={feature.live}
            state="live"
            label={tr(locale, "上线", "Live")}
            title={deployTitle(feature.evidence.deploy)}
          >
            {deployNote(feature, locale)}
          </DeliveryRow>
          {newest && (
            <>
              <dt className="pl-3.5 text-faint-foreground">{tr(locale, "评审", "Review")}</dt>
              <dd className="min-w-0 text-foreground">{reviewText(newest, locale)}</dd>
            </>
          )}
        </dl>
      </InspectorSection>

      {feature.chain_proof && (
        <InspectorSection
          title={tr(locale, "链式验证证明", "Chain Verification Proof")}
          icon={<ShieldCheck size={12} />}
        >
          <div className="flex flex-col gap-1.5 rounded-control border border-surface-border bg-page-canvas px-2.5 py-2 text-caption">
            <div className="flex flex-wrap items-center gap-2">
              <span
                className={cx(
                  "rounded-chip px-1.5 py-px text-micro font-medium",
                  feature.chain_proof.kind === "verified"
                    ? "bg-ok-tint text-success"
                    : "bg-wait-tint text-warning",
                )}
              >
                {feature.chain_proof.kind === "verified"
                  ? tr(locale, "已闭环", "Verified")
                  : tr(locale, "待闭环", "Pending")}
              </span>
              {feature.chain_proof.proof_hash && (
                <span
                  className="truncate font-mono text-micro text-foreground"
                  title={feature.chain_proof.proof_hash}
                >
                  {feature.chain_proof.proof_hash.slice(0, 19)}…
                </span>
              )}
            </div>
            {feature.chain_proof.reason && (
              <p className="text-micro text-muted-foreground">{feature.chain_proof.reason}</p>
            )}
            {feature.chain_proof.base_commit && (
              <p className="font-mono text-micro text-faint-foreground">
                Base {feature.chain_proof.base_commit.slice(0, 12)} · {feature.chain_proof.changed_files.length}{" "}
                {tr(locale, "个生产变更文件", "prod file(s)")}
              </p>
            )}
            {(feature.chain_proof.verified_children.length > 0 || feature.chain_proof.missing_children.length > 0) && (
              <div className="flex flex-wrap items-center gap-1">
                <span className="text-micro text-faint-foreground">{tr(locale, "子模块：", "Children:")}</span>
                {feature.chain_proof.verified_children.map((cid) => (
                  <button
                    key={`ok:${cid}`}
                    type="button"
                    onClick={() => onSelectNode(cid)}
                    className={cx(
                      "rounded-chip bg-ok-tint px-1.5 py-px text-micro text-success hover:underline",
                      FOCUS_RING,
                    )}
                  >
                    {cid}
                  </button>
                ))}
                {feature.chain_proof.missing_children.map((cid) => (
                  <button
                    key={`miss:${cid}`}
                    type="button"
                    onClick={() => onSelectNode(cid)}
                    className={cx(
                      "rounded-chip bg-wait-tint px-1.5 py-px text-micro text-warning hover:underline",
                      FOCUS_RING,
                    )}
                  >
                    {cid}
                  </button>
                ))}
              </div>
            )}
            {feature.chain_proof.production_dependencies.length > 0 && (
              <p className="text-micro text-faint-foreground">
                {tr(locale, "生产依赖：", "Production deps: ")}
                <span className="font-mono">{feature.chain_proof.production_dependencies.join(", ")}</span>
              </p>
            )}
          </div>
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
                        <span className={cx("size-1.5 rounded-full", STATE_INFO[child.feature.state].dot)} />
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
              <li key={objective.id ?? objective.title ?? "obj"} className="flex min-w-0 items-baseline gap-2 text-caption">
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
                  <p className="truncate font-mono text-micro text-foreground" title={filePath}>
                    {filePath}
                  </p>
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
                          <span className={cx("size-1.5 shrink-0 rounded-full", STATE_INFO[coOwner.state].dot)} />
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
            <a href="#/coverage" className={cx("rounded-chip text-micro normal-case tracking-normal text-info hover:underline", FOCUS_RING)}>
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

/** A delivery fact: its state's dot lit when the evidence holds. */
function DeliveryRow({
  on,
  state,
  label,
  title,
  children,
}: {
  on: boolean;
  state: "implemented" | "verified" | "live";
  label: string;
  title?: string;
  children: ReactNode;
}) {
  return (
    <>
      <dt className="inline-flex items-center gap-1.5 text-faint-foreground">
        <span className={cx("size-1.5 rounded-full", on ? STATE_INFO[state].dot : "bg-surface-border")} />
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
          title={stateLabel(target.state, locale)}
          className={cx("size-2 shrink-0 rounded-full", STATE_INFO[target.state].dot)}
        />
      )}
      {note && <span className="hidden max-w-[110px] truncate text-micro text-faint-foreground sm:inline">{note}</span>}
    </button>
  );
}

function GroupDetailBody({
  node,
  tree,
  locale,
  onSelectNode,
}: {
  node: MindMapTreeNode;
  tree: FeatureMindMapTree;
  locale: FeatureLocale;
  onSelectNode: (nodeId: string) => void;
}) {
  return (
    <div className="flex flex-col gap-4">
      <InspectorSection title={tr(locale, "状态分布", "By state")}>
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
