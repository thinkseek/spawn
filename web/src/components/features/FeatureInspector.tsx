import {
  ArrowLeft,
  ArrowRight,
  ArrowUpRight,
  Crosshair,
  ExternalLink,
  FileCode,
  FlaskConical,
  GitBranch,
  Link2,
  MessageSquareText,
  OctagonAlert,
  ShieldAlert,
  ShieldCheck,
  UserRoundX,
} from "lucide-react";
import { memo, useMemo, type ReactNode } from "react";

import {
  categoryLabel,
  formatMetricPair,
  formatSpeedup,
  sourceLabel as abSourceLabel,
  verdictLabel as abVerdictLabel,
  type FeatureAbRollup,
} from "../../abExperiments";
import { clockTime, relativeTime } from "../../format";
import {
  CHAIN_TIER_LABEL,
  FEATURE_TRUTH_KINDS,
  PRIORITY_BAND_STYLE,
  TRUTH_INFO,
  blockerText,
  deployNote,
  featureKindLabel,
  featureSummary,
  featureTitle,
  featureTruthBlurb,
  featureTruthLabel,
  gapText,
  isExternal,
  isSafeHttpUrl,
  landingLabel,
  missionText,
  newestVerification,
  objectiveName,
  ownerText,
  relationLabel,
  sourceLabel,
  verificationNote,
  type Feature,
  type FeatureDeploy,
  type FeatureLanding,
  type FeatureLocale,
  type FeatureMission,
  type FeatureTask,
} from "../../features";
import {
  RELATION_META,
  getSharedCoOwners,
  isHierarchyRedundantRelation,
  mindMapNodeTitle,
  type FeatureMindMapTree,
  type FileIndex,
  type MindMapTreeNode,
  type RelationIndex,
} from "../../featuresGraph";
import {
  featureTruthSummaryFor,
  purityCodeLabel,
  type FeatureTruthResponse,
} from "../../featureCoverage";
import { openMasterWithContext } from "../../masterContext";
import {
  baselineTtlLabel,
  evidenceGapLabel,
  evidenceGapNextStep,
  humanizeTruthReason,
} from "../../featureStatusVisual";
import {
  AdtContractCard,
  CHIP_MUTED,
  CloseBtn,
  FOCUS_RING,
  FoldSection,
  INSET_BOX,
  NoticeBanner,
  StartTruncatedPath,
  ToneChip,
  cx,
  taskStateLabel,
  tr,
  useLocale,
  verdictLabel,
} from "../ui";

function TruthBadge({ feature, locale }: { feature: Feature; locale: FeatureLocale }) {
  const { kind } = feature.single_truth;
  const info = TRUTH_INFO[kind];
  return (
    <span
      data-single-truth-badge={kind}
      title={featureTruthBlurb(kind, locale)}
      className={cx(
        "inline-flex shrink-0 items-center gap-1 rounded-chip px-1.5 py-px text-micro font-medium ring-1 ring-inset",
        info.badge,
      )}
    >
      {kind === "unverified_live_drift" ? (
        <ShieldAlert size={10} aria-hidden="true" />
      ) : kind === "verified" || kind === "live" ? (
        <ShieldCheck size={10} aria-hidden="true" />
      ) : (
        <span className={cx("size-1.5 rounded-full", info.dot)} />
      )}
      {featureTruthLabel(kind, locale)}
    </span>
  );
}

export interface FeatureInspectorProps {
  mission: FeatureMission;
  node: MindMapTreeNode;
  tree: FeatureMindMapTree;
  fileIndex: FileIndex;
  relationIndex: RelationIndex;
  truth?: FeatureTruthResponse | null;
  abRollup?: FeatureAbRollup | null;
  wideAt?: "lg" | "xl";
  overlay?: boolean;
  onSelectNode: (nodeId: string) => void;
  onOpenSession: (sessionId: string) => void;
  onClose: () => void;
}

const Section = (p: { title: string; icon?: ReactNode; children: ReactNode }) => (
  <section className="flex flex-col gap-1.5">
    <h3 className="flex items-center gap-1.5 text-micro font-medium uppercase tracking-[0.06em] text-faint-foreground">
      {p.icon}
      <span>{p.title}</span>
    </h3>
    {p.children}
  </section>
);

export const FeatureInspector = memo(function FeatureInspector(p: FeatureInspectorProps) {
  const { mission, node, tree, fileIndex, relationIndex, truth = null, abRollup = null, wideAt = "lg", overlay = false } = p;
  const { locale, t } = useLocale();
  const feature = node.feature;
  const truthSummary = useMemo(
    () => (feature ? featureTruthSummaryFor(truth, feature.id) : null),
    [truth, feature],
  );
  const title = mindMapNodeTitle(node, locale, missionText(mission, locale));
  const issueCount = truthSummary
    ? truthSummary.truthErrors +
      truthSummary.purityErrors +
      truthSummary.truthWarnings +
      truthSummary.purityWarnings
    : 0;

  return (
    <aside
      aria-label={t(`详情：${title}`, `Inspector: ${title}`)}
      className={cx(
        "flex h-full w-full flex-col bg-surface",
        overlay
          ? "min-h-0"
          : cx(
              "border-l border-surface-border",
              wideAt === "xl"
                ? "xl:w-[420px] xl:shrink-0"
                : "lg:w-[390px] xl:w-[420px] lg:shrink-0",
            ),
      )}
    >
      <header className="flex shrink-0 items-start gap-2 border-b border-surface-border px-4 py-3">
        <div className="min-w-0 flex-1">
          <div className="flex flex-wrap items-center gap-1.5">
            {feature ? (
              <>
                <TruthBadge feature={feature} locale={locale} />
                {feature.priority && (
                  <>
                    <span
                      data-priority-band={feature.priority.band}
                      className={cx(
                        "tnum inline-flex items-center rounded-chip px-1.5 py-px font-mono text-micro font-semibold ring-1 ring-inset",
                        PRIORITY_BAND_STYLE[feature.priority.band],
                      )}
                    >
                      {feature.priority.band} · {feature.priority.priority_score}
                    </span>
                    <span
                      data-chain-tier={feature.priority.chain}
                      className={cx(
                        "inline-flex items-center rounded-chip px-1.5 py-px text-micro font-medium ring-1 ring-inset",
                        CHAIN_TIER_LABEL[feature.priority.chain].badge,
                      )}
                    >
                      {CHAIN_TIER_LABEL[feature.priority.chain][locale]}
                    </span>
                  </>
                )}
                {feature.kind !== "capability" && (
                  <span title={feature.kind} className={CHIP_MUTED}>
                    {featureKindLabel(feature.kind, locale)}
                  </span>
                )}
                {truthSummary && truthSummary.status !== "clean" && (
                  <ToneChip tone={truthSummary.status === "error" ? "fail" : "warn"}>
                    {t(
                      `${issueCount} 个依赖问题`,
                      `${issueCount} dependency issue${issueCount === 1 ? "" : "s"}`,
                    )}
                  </ToneChip>
                )}
              </>
            ) : (
              <span className="rounded-chip bg-surface-selected px-1.5 py-px text-micro font-medium text-muted-foreground">
                {node.nodeKind === "mission"
                  ? t(`任务 #${mission.id}`, `Mission #${mission.id}`)
                  : t("分支分组", "Branch group")}
              </span>
            )}
          </div>
          <h2
            className="mt-1.5 text-body font-semibold text-foreground"
            title={feature && title !== feature.title ? feature.title : undefined}
          >
            {title}
          </h2>
          {feature && title !== feature.title && (
            <p className="mt-0.5 text-caption text-muted-foreground">{feature.title}</p>
          )}
        </div>
        {feature && (
          <button
            type="button"
            onClick={() =>
              openMasterWithContext({ kind: "feature", id: feature.id, title: feature.title })
            }
            title={t("带着这个功能的上下文问主控", "Ask Master about this feature")}
            className={cx(
              "inline-flex h-7 shrink-0 items-center gap-1.5 rounded-control px-2 text-caption font-medium text-muted-foreground hover:bg-surface-hover hover:text-foreground",
              FOCUS_RING,
            )}
          >
            <MessageSquareText size={13} aria-hidden="true" />
            {t("问主控", "Ask Master")}
          </button>
        )}
        <CloseBtn
          onClick={p.onClose}
          label={t("关闭详情", "Close inspector")}
          title={t("关闭详情（Esc）", "Close inspector (Esc)")}
        />
      </header>

      <div className="min-h-0 flex-1 overflow-y-auto px-4 py-3.5">
        {feature ? (
          <FeatureDetailBody
            feature={feature}
            mission={mission}
            tree={tree}
            fileIndex={fileIndex}
            relationIndex={relationIndex}
            truthSummary={truthSummary}
            abRollup={abRollup}
            onSelectNode={p.onSelectNode}
            onOpenSession={p.onOpenSession}
          />
        ) : (
          <GroupDetailBody mission={mission} node={node} tree={tree} onSelectNode={p.onSelectNode} />
        )}
      </div>
    </aside>
  );
});

const SEV_LABEL: Record<string, readonly [string, string]> = {
  error: ["阻断", "error"],
  warn: ["警告", "warn"],
  info: ["提示", "info"],
};

const OBJ_STATUS: Record<string, readonly [string, string]> = {
  open: ["进行中", "open"],
  met: ["已达成", "met"],
  dropped: ["已放弃", "dropped"],
  superseded: ["已替代", "superseded"],
};

function FeatureDetailBody(p: {
  feature: Feature;
  mission: FeatureMission;
  tree: FeatureMindMapTree;
  fileIndex: FileIndex;
  relationIndex: RelationIndex;
  truthSummary: ReturnType<typeof featureTruthSummaryFor>;
  abRollup: FeatureAbRollup | null;
  onSelectNode: (nodeId: string) => void;
  onOpenSession: (sessionId: string) => void;
}) {
  const { feature, mission, tree, fileIndex, relationIndex, truthSummary, abRollup, onSelectNode, onOpenSession } = p;
  const { locale, t } = useLocale();
  const links = useMemo(() => {
    const outgoing = (relationIndex.outgoing[feature.id] ?? []).filter(
      (r) => !isHierarchyRedundantRelation(tree, feature.id, r),
    );
    const incoming = (relationIndex.incoming[feature.id] ?? []).filter(
      (r) => !isHierarchyRedundantRelation(tree, r.source, { kind: r.kind, target: feature.id }),
    );
    return [
      ...outgoing.map((r) => ({
        key: `out:${r.kind}:${r.target}`,
        out: true,
        badge: RELATION_META[r.kind].badgeClass,
        label: relationLabel(r.kind, locale),
        target: r.targetFeature,
        fallback: r.target,
        note: r.label,
        id: r.target,
      })),
      ...incoming.map((r) => ({
        key: `in:${r.kind}:${r.source}`,
        out: false,
        badge: RELATION_META[r.kind].badgeClass,
        label: relationLabel(r.kind, locale, true),
        target: r.sourceFeature,
        fallback: r.source,
        note: null,
        id: r.source,
      })),
    ];
  }, [relationIndex, tree, feature.id, locale]);

  const { newest, recentTasks, gateGapTasks } = useMemo(() => {
    const tasks = feature.evidence.tasks;
    let best: FeatureTask | null = null;
    for (const item of tasks) {
      if (!best || (item.updated_at_ms ?? 0) > (best.updated_at_ms ?? 0)) best = item;
    }
    const recent = [...tasks]
      .sort((a, b) => (b.updated_at_ms ?? 0) - (a.updated_at_ms ?? 0) || (b.id ?? 0) - (a.id ?? 0))
      .slice(0, 4);
    return { newest: best, recentTasks: recent, gateGapTasks: recent.filter((tk) => tk.gate_gap?.missing) };
  }, [feature.evidence.tasks]);

  const intentById = useMemo(
    () => (feature.derives_from.length > 0 ? new Map(mission.intent.map((c) => [c.id, c])) : null),
    [mission.intent, feature.derives_from.length > 0],
  );
  const recentAb = useMemo(
    () => (abRollup && abRollup.experiments.length > 0 ? abRollup.experiments.slice(-4).reverse() : []),
    [abRollup],
  );
  const fileRows = useMemo(
    () => feature.files.map((fp) => ({ fp, coOwners: getSharedCoOwners(fileIndex, fp, feature.id) })),
    [fileIndex, feature.files, feature.id],
  );
  const landedText = useMemo(() => landingText(feature, locale), [feature, locale]);

  const parentNode = feature.parent ? tree.nodes[feature.parent] : null;
  const childIds = tree.nodes[feature.id]?.children ?? [];
  const summary = featureSummary(feature, locale);
  const nameOf = (n: { title: string; feature: Feature | null } | undefined, fallback: string) =>
    n?.feature ? featureTitle(n.feature, locale) : (n?.title ?? fallback);
  const verifiedAt = newestVerification(feature)?.at_ms ?? null;
  const truthCount = truthSummary
    ? truthSummary.truthFindings.length + truthSummary.purityFindings.length
    : 0;
  const ownerSession = feature.owner?.session_id ?? feature.last_owner?.session_id ?? null;
  const ownerLabel =
    ownerText(feature.owner) ??
    (feature.last_owner ? `${t("最近负责人：", "Last: ")}${ownerText(feature.last_owner) ?? ""}` : null);
  const deliveryRows = [
    {
      key: "landed",
      on: feature.implemented,
      dot: feature.implemented ? "bg-info" : "bg-surface-border",
      label: t("落地", "Landed"),
      body: landedText,
    },
    {
      key: "verified",
      on: feature.verified,
      dot: feature.verified ? "bg-ok-mark" : "bg-surface-border",
      label: t("验证", "Verified"),
      body: (
        <>
          {verificationNote(feature, locale)}
          {verifiedAt ? <span className="text-faint-foreground"> · {relativeTime(verifiedAt, locale)}</span> : null}
        </>
      ),
    },
    {
      key: "live",
      on: feature.live,
      dot:
        feature.single_truth.kind === "unverified_live_drift"
          ? TRUTH_INFO.unverified_live_drift.dot
          : feature.live
            ? TRUTH_INFO.live.dot
            : "bg-surface-border",
      label: t("上线", "Live"),
      title: deployTitle(feature.evidence.deploy),
      body: (
        <>
          {deployNote(feature, locale)}
          {feature.single_truth.kind === "unverified_live_drift" && (
            <span className="ml-1.5 text-destructive">({t("未验漂移", "unverified drift")})</span>
          )}
        </>
      ),
    },
  ];

  return (
    <div className="flex flex-col gap-4">
      {summary && <p className="text-label text-muted-foreground">{summary}</p>}

      {feature.blocked && (
        <NoticeBanner tone="fail" icon={<OctagonAlert size={14} />}>
          {blockerText(feature.blocked, locale)}
        </NoticeBanner>
      )}

      {feature.priority && (
        <Section
          title={t(
            `重要性与热点 · ${feature.priority.band} (${feature.priority.priority_score}/100)`,
            `Importance & Heat · ${feature.priority.band} (${feature.priority.priority_score}/100)`,
          )}
        >
          <div className="flex flex-col gap-1.5 text-micro">
            <div className="flex h-2 w-full overflow-hidden rounded-full bg-inset">
              <div
                style={{ width: `${Math.round((55 * feature.priority.fatality_score) / 100)}%` }}
                className="h-full bg-destructive/80"
                title={t(`致命度 ${feature.priority.fatality_score} (55%)`, `Fatality ${feature.priority.fatality_score} (55%)`)}
              />
              <div
                style={{ width: `${Math.round((30 * feature.priority.heat_score) / 100)}%` }}
                className="h-full bg-warning/85"
                title={t(`代码热度 ${feature.priority.heat_score} (30%)`, `Code heat ${feature.priority.heat_score} (30%)`)}
              />
              <div
                style={{ width: `${Math.round((15 * feature.priority.blast_score) / 100)}%` }}
                className="h-full bg-info/85"
                title={t(`影响半径 ${feature.priority.blast_score} (15%)`, `Blast radius ${feature.priority.blast_score} (15%)`)}
              />
            </div>
            <div className="tnum flex flex-wrap items-center gap-x-3 gap-y-1 text-muted-foreground">
              <span>{t(`致命 ${feature.priority.fatality_score}`, `Fatality ${feature.priority.fatality_score}`)}</span>
              <span>{t(`热度 ${feature.priority.heat_score} (${feature.priority.churn_commits}c/30d)`, `Heat ${feature.priority.heat_score} (${feature.priority.churn_commits}c/30d)`)}</span>
              <span>{t(`影响 ${feature.priority.blast_score} (入度 ${feature.priority.fan_in}${feature.priority.cross_repo ? "+跨仓" : ""})`, `Blast ${feature.priority.blast_score} (fan ${feature.priority.fan_in}${feature.priority.cross_repo ? "+xrepo" : ""})`)}</span>
              {feature.priority.friction_hits > 0 && (
                <span className="text-destructive">{t(`14d 摩擦 ${feature.priority.friction_hits}`, `14d friction ${feature.priority.friction_hits}`)}</span>
              )}
              {feature.priority.unproven_penalty > 0 && (
                <span className="text-warning">{t(`未验风险 +${feature.priority.unproven_penalty}`, `Unproven +${feature.priority.unproven_penalty}`)}</span>
              )}
            </div>
          </div>
        </Section>
      )}

      <Section title={t("负责人", "Owner")}>
        <div className="flex flex-col gap-1.5">
          {feature.unowned && (
            <span className="inline-flex w-fit items-center gap-1 rounded-chip bg-muted px-2 py-0.5 text-micro text-muted-foreground">
              <UserRoundX size={11} /> {t("待认领（暂无在途任务）", "Unowned (no task in flight)")}
            </span>
          )}
          {ownerLabel === null ? (
            <p className="text-caption text-faint-foreground">
              {t("尚未分配任务。", "No task assigned yet.")}
            </p>
          ) : (
            <div className="flex flex-wrap items-center gap-2 text-caption text-muted-foreground">
              <span className="min-w-0 truncate text-foreground">{ownerLabel}</span>
              {ownerSession && (
                <button
                  type="button"
                  onClick={() => onOpenSession(ownerSession)}
                  className={cx(
                    "inline-flex shrink-0 items-center gap-0.5 rounded-chip bg-info-tint px-2 py-0.5 text-micro font-medium text-info hover:underline",
                    FOCUS_RING,
                  )}
                >
                  {t("打开会话", "Open session")} <ArrowUpRight size={11} />
                </button>
              )}
            </div>
          )}
        </div>
      </Section>

      <Section
        title={t(
          `交付状态 · ${feature.evidence.tasks_total} 个任务`,
          `Delivery status · ${feature.evidence.tasks_total} task${feature.evidence.tasks_total === 1 ? "" : "s"}`,
        )}
      >
        <dl className="grid grid-cols-[auto_1fr] gap-x-3 gap-y-1.5 text-caption">
          {deliveryRows.map((row) => (
            <div key={row.key} className="contents">
              <dt className="inline-flex items-center gap-1.5 text-faint-foreground">
                <span className={cx("size-1.5 rounded-full", row.dot)} />
                {row.label}
              </dt>
              <dd className={cx("min-w-0", row.on ? "text-foreground" : "text-muted-foreground")} title={row.title}>
                {row.body}
              </dd>
            </div>
          ))}
          {newest && (
            <>
              <dt className="pl-3.5 text-faint-foreground">{t("评审", "Review")}</dt>
              <dd className="min-w-0 text-foreground">{reviewText(newest, locale)}</dd>
            </>
          )}
        </dl>
        {gateGapTasks.length > 0 && (
          <div
            data-gate-evidence-gap="true"
            className="mt-1.5 flex flex-col gap-1 rounded-control border border-warning/35 bg-wait-tint px-2.5 py-2 text-micro"
          >
            <p className="font-medium text-warning">
              {t("门禁缺证阻断（GATE_EVIDENCE_GAP）", "Gate evidence gap (GATE_EVIDENCE_GAP)")}
            </p>
            {gateGapTasks.map((tk) => (
              <div key={tk.id ?? "gap"} className="flex flex-col gap-0.5 text-foreground">
                <div className="flex flex-wrap items-center gap-1.5 font-mono text-faint-foreground">
                  {tk.id !== null && (
                    <a
                      href={`#/missions?mission=${mission.id}&task=${tk.id}`}
                      className={cx("font-medium text-info hover:underline", FOCUS_RING)}
                    >
                      #{tk.id}
                    </a>
                  )}
                  {tk.gate_gap?.event !== null && tk.gate_gap?.event !== undefined && (
                    <span>event #{tk.gate_gap.event}</span>
                  )}
                  {tk.gate_gap?.at_ms ? <span>· {relativeTime(tk.gate_gap.at_ms, locale)}</span> : null}
                </div>
                <p className="break-words text-foreground">{tk.gate_gap?.missing}</p>
              </div>
            ))}
          </div>
        )}
        {recentTasks.length > 0 && (
          <ul
            data-linked-tasks="true"
            className={cx(INSET_BOX, "mt-1.5 flex flex-col divide-y divide-surface-border p-2 text-micro")}
          >
            {recentTasks.map((tk, i) => {
              const cand = tk.candidate ? tk.candidate.slice(0, 8) : null;
              const landed = tk.landed_commit ? tk.landed_commit.slice(0, 8) : null;
              const squashed = Boolean(tk.landed_commit && tk.candidate && tk.landed_commit !== tk.candidate);
              return (
                <li key={tk.id ?? i} className="flex flex-col gap-0.5 py-1 first:pt-0 last:pb-0">
                  <div className="flex flex-wrap items-center gap-1.5">
                    {tk.id !== null ? (
                      <a
                        href={`#/missions?mission=${mission.id}&task=${tk.id}`}
                        className={cx("font-mono font-medium text-info hover:underline", FOCUS_RING)}
                      >
                        #{tk.id}
                      </a>
                    ) : (
                      <span className="font-mono text-faint-foreground">#?</span>
                    )}
                    <span className={CHIP_MUTED}>{taskStateLabel(tk.state, locale)}</span>
                    {tk.objective !== null && (
                      <span className="font-mono text-faint-foreground">
                        {objectiveName(mission.id, tk.objective)}
                      </span>
                    )}
                    {tk.updated_at_ms ? (
                      <span className="text-faint-foreground">{relativeTime(tk.updated_at_ms, locale)}</span>
                    ) : null}
                    {tk.session_id && (
                      <button
                        type="button"
                        onClick={() => onOpenSession(tk.session_id!)}
                        className={cx("ml-auto inline-flex items-center gap-0.5 text-info hover:underline", FOCUS_RING)}
                      >
                        {t("会话", "Session")} <ArrowUpRight size={10} />
                      </button>
                    )}
                  </div>
                  {(cand || landed) && (
                    <div className="flex flex-wrap items-center gap-1.5 font-mono text-faint-foreground">
                      {squashed ? (
                        <span
                          data-squash-commit-mismatch="true"
                          className="text-warning"
                          title={t(
                            `Squash 实际落地 ${tk.landed_commit} 与已签候选 ${tk.candidate} 不同`,
                            `Squash landed ${tk.landed_commit} differs from signed candidate ${tk.candidate}`,
                          )}
                        >
                          {t(`Squash 落地 ${landed} ≠ 已签候选 ${cand}`, `Squash landed ${landed} ≠ signed cand ${cand}`)}
                        </span>
                      ) : landed ? (
                        <span title={tk.landed_commit ?? undefined}>
                          {t(`落地 ${landed}`, `landed ${landed}`)}
                        </span>
                      ) : (
                        <span title={tk.candidate ?? undefined}>
                          {t(`候选 ${cand}`, `cand ${cand}`)}
                        </span>
                      )}
                    </div>
                  )}
                </li>
              );
            })}
          </ul>
        )}
      </Section>

      <SingleTruthPanel feature={feature} mission={mission} onSelectNode={onSelectNode} />

      {feature.derives_from.length > 0 && (
        <Section title={t("根意图（Rule ①）", "Root intent (Rule ①)")} icon={<Crosshair size={12} />}>
          <ul className="flex flex-col gap-1">
            {feature.derives_from.map((cid) => {
              const c = intentById?.get(cid);
              const detail = c
                ? [
                    c.examples.length ? `${t("示例", "Examples")}: ${c.examples.join("; ")}` : "",
                    c.counterexamples.length ? `${t("反例", "Counterexamples")}: ${c.counterexamples.join("; ")}` : "",
                  ]
                    .filter(Boolean)
                    .join("\n")
                : undefined;
              return (
                <li key={cid} title={detail || undefined} className={cx("flex min-w-0 items-baseline gap-2", INSET_BOX)}>
                  <span className={cx("shrink-0 font-mono", CHIP_MUTED)}>{cid}</span>
                  <span className="min-w-0 flex-1 text-caption text-foreground">
                    {c?.statement ?? t("未在注册表中声明此意图", "this intent is not declared in the registry")}
                  </span>
                </li>
              );
            })}
          </ul>
        </Section>
      )}

      {feature.gaps.length > 0 && (
        <Section title={t(`待补缺口（${feature.gaps.length}）`, `Gaps (${feature.gaps.length})`)}>
          <div className="flex flex-wrap gap-1.5">
            {feature.gaps.map((g) => (
              <ToneChip key={g.kind + g.objectives.join(",")} tone="warn" title={g.detail ?? undefined} className="px-2 py-0.5 font-normal">
                {gapText(g, mission.id, locale)}
              </ToneChip>
            ))}
          </div>
        </Section>
      )}

      {links.length > 0 && (
        <Section title={t(`能力关联（${links.length}）`, `Links (${links.length})`)} icon={<Link2 size={12} />}>
          <div className="flex flex-col gap-1">
            {links.map((r) => (
              <button
                key={r.key}
                type="button"
                onClick={() => onSelectNode(r.id)}
                className={cx("flex w-full items-center gap-2 text-left transition-colors hover:bg-surface-hover", INSET_BOX, FOCUS_RING)}
              >
                {r.out ? <ArrowRight size={11} className="shrink-0 text-faint-foreground" /> : <ArrowLeft size={11} className="shrink-0 text-faint-foreground" />}
                <span className={cx("shrink-0 rounded-chip px-1.5 py-px text-micro font-medium", r.badge)}>
                  {r.label}
                </span>
                <span className="min-w-0 flex-1 truncate text-caption text-foreground">
                  {r.target ? featureTitle(r.target, locale) : r.fallback}
                </span>
                {r.target && (
                  <span
                    title={featureTruthLabel(r.target.single_truth.kind, locale)}
                    className={cx("size-2 shrink-0 rounded-full", TRUTH_INFO[r.target.single_truth.kind].dot)}
                  />
                )}
                {r.note && (
                  <span className="hidden max-w-[110px] truncate text-micro text-faint-foreground sm:inline">
                    {r.note}
                  </span>
                )}
              </button>
            ))}
          </div>
        </Section>
      )}

      {(parentNode || childIds.length > 0 || feature.tags.length > 0) && (
        <Section title={t("层级与标签", "Hierarchy & tags")} icon={<GitBranch size={12} />}>
          <div className="flex flex-col gap-2">
            {parentNode && (
              <div className="flex items-center gap-2 text-caption">
                <span className="text-faint-foreground">{t("上级", "Parent")}</span>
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
                  {t(`下级（${childIds.length}）`, `Children (${childIds.length})`)}
                </span>
                {childIds.slice(0, 8).map((cid) => {
                  const child = tree.nodes[cid];
                  if (!child) return null;
                  return (
                    <button
                      key={cid}
                      type="button"
                      onClick={() => onSelectNode(cid)}
                      className={cx(
                        "inline-flex max-w-full items-center gap-1 rounded-chip bg-muted px-2 py-0.5 text-micro text-foreground hover:bg-surface-hover",
                        FOCUS_RING,
                      )}
                    >
                      {child.feature && (
                        <span className={cx("size-1.5 rounded-full", TRUTH_INFO[child.feature.single_truth.kind].dot)} />
                      )}
                      <span className="truncate">{nameOf(child, cid)}</span>
                    </button>
                  );
                })}
                {childIds.length > 8 && (
                  <span className="text-micro text-faint-foreground">
                    {t(`另有 ${childIds.length - 8} 项`, `+${childIds.length - 8} more`)}
                  </span>
                )}
              </div>
            )}
            {feature.tags.length > 0 && (
              <div className="flex flex-wrap gap-1">
                {feature.tags.map((tag) => (
                  <span key={tag} className={cx("font-mono", CHIP_MUTED)}>
                    #{tag}
                  </span>
                ))}
              </div>
            )}
          </div>
        </Section>
      )}

      {abRollup && abRollup.total > 0 && (
        <Section
          title={t(`隐式关联 A/B 实验（${abRollup.total}）`, `Linked A/B Trail (${abRollup.total})`)}
          icon={<FlaskConical size={12} className="text-success" />}
        >
          <div className={cx(INSET_BOX, "flex flex-col gap-2 p-2.5 text-caption")}>
            <div className="flex flex-wrap items-center justify-between gap-2 text-micro">
              <span className="tnum font-mono font-semibold text-success">
                {t("累积 E2E ", "Chained E2E ")}
                {formatSpeedup(abRollup.chainedE2e)}
              </span>
              <span className="tnum text-muted-foreground">
                {t(
                  `通过 ${abRollup.accepted} · 拒绝 ${abRollup.rejected} · 功/性/策 ${abRollup.byCategory.feature}/${abRollup.byCategory.performance}/${abRollup.byCategory.policy}`,
                  `${abRollup.accepted} ok · ${abRollup.rejected} rej · F/P/S ${abRollup.byCategory.feature}/${abRollup.byCategory.performance}/${abRollup.byCategory.policy}`,
                )}
              </span>
            </div>
            <ul className="divide-y divide-surface-border">
              {recentAb.map((e, i) => (
                <li key={`${e.seq}-${i}`} data-ab-trace-row="true" className="flex items-center justify-between gap-2 py-1 text-micro">
                  <div className="min-w-0 flex-1">
                    <div className="flex items-center gap-1.5">
                      <span className="truncate font-medium text-foreground">{e.stage_id ?? (e.title || `#${e.task_id ?? "?"}`)}</span>
                      {e.task_id !== null && (
                        <a
                          href={`#/missions?mission=${mission.id}&task=${e.task_id}`}
                          className={cx("shrink-0 font-mono text-info hover:underline", FOCUS_RING)}
                        >
                          #{e.task_id}
                        </a>
                      )}
                    </div>
                    <div className="truncate font-mono text-faint-foreground">
                      {categoryLabel(e.category, locale)} · {abSourceLabel(e.source_kind, locale)} · {formatMetricPair(e)}
                      {e.candidate ? ` · ${e.candidate.slice(0, 8)}` : ""}
                      {e.anchor_ref ? ` · anchor:${e.anchor_ref.slice(0, 8)}` : ""}
                      {` · ${relativeTime(e.at_ms, locale)}`}
                    </div>
                  </div>
                  <ToneChip tone={e.gate_verdict !== "accepted" || e.bench_verdict === "regressed" ? "fail" : e.bench_verdict === "improved" ? "ok" : "idle"}>
                    {e.speedup !== null ? formatSpeedup(e.speedup) : abVerdictLabel(e.bench_verdict ?? e.gate_verdict, locale)}
                  </ToneChip>
                </li>
              ))}
            </ul>
            <a
              href={`#/scorecard?feature=${encodeURIComponent(feature.id)}&mission=${mission.id}`}
              className={cx("inline-flex items-center gap-1 self-start text-micro font-medium text-info hover:underline", FOCUS_RING)}
            >
              {t("在 A/B 实验台查看完整来时轨迹", "Open full A/B trail in Scorecard")}
              <ArrowUpRight size={11} />
            </a>
          </div>
        </Section>
      )}

      {feature.objective_rows.length > 0 && (
        <Section title={t(`目标（${feature.objective_rows.length}）`, `Objectives (${feature.objective_rows.length})`)}>
          <ul className="flex flex-col gap-1">
            {feature.objective_rows.map((o) => (
              <li key={o.id ?? o.title ?? "obj"} className="min-w-0 text-caption">
                <div className="flex min-w-0 items-baseline gap-2">
                  <span className="shrink-0 font-mono text-micro text-faint-foreground">
                    {objectiveName(mission.id, o.id)}
                  </span>
                  <span className="min-w-0 flex-1 text-foreground">
                    {o.title ?? t("未命名目标", "Untitled objective")}
                  </span>
                  {o.status && (
                    <span className={cx("shrink-0", CHIP_MUTED)}>
                      {Object.hasOwn(OBJ_STATUS, o.status)
                        ? t(OBJ_STATUS[o.status][0], OBJ_STATUS[o.status][1])
                        : o.status}
                    </span>
                  )}
                </div>
                <AdtContractCard contract={o.adt_contract} />
              </li>
            ))}
          </ul>
        </Section>
      )}

      {fileRows.length > 0 && (
        <FoldSection
          title={t(`关联文件（${fileRows.length}）`, `Files (${fileRows.length})`)}
          icon={<FileCode size={12} />}
          defaultOpen={fileRows.length <= 5}
        >
          <ul className="flex flex-col gap-1.5">
            {fileRows.map(({ fp, coOwners }) => (
              <li
                key={fp}
                className={cx(
                  "rounded-control border px-2.5 py-1.5",
                  coOwners.length ? "border-info/30 bg-info-tint/35" : "border-surface-border bg-page-canvas",
                )}
              >
                <StartTruncatedPath path={fp} className="font-mono text-micro text-foreground" />
                {coOwners.length > 0 && (
                  <div className="mt-1.5 flex flex-wrap items-center gap-1">
                    <span className="text-micro text-faint-foreground">{t("同时属于：", "Also in:")}</span>
                    {coOwners.map((co) => (
                      <button
                        key={co.id}
                        type="button"
                        onClick={() => onSelectNode(co.id)}
                        className={cx(
                          "inline-flex max-w-full items-center gap-1 rounded-chip bg-surface px-1.5 py-px text-micro text-info shadow-hairline hover:bg-surface-hover hover:underline",
                          FOCUS_RING,
                        )}
                      >
                        <span className={cx("size-1.5 shrink-0 rounded-full", TRUTH_INFO[co.single_truth.kind].dot)} />
                        <span className="truncate">{nameOf(tree.nodes[co.id], co.title)}</span>
                      </button>
                    ))}
                  </div>
                )}
              </li>
            ))}
          </ul>
        </FoldSection>
      )}

      {feature.sources.length > 0 && (
        <Section title={t(`来源（${feature.sources.length}）`, `Sources (${feature.sources.length})`)}>
          <div className="flex flex-wrap gap-1.5">
            {feature.sources.map((s) => {
              const label = sourceLabel(s);
              const title = s.title ?? s.ref;
              return isExternal(s) && isSafeHttpUrl(s.url) ? (
                <a
                  key={s.ref}
                  href={s.url}
                  target="_blank"
                  rel="noopener noreferrer"
                  title={title}
                  className="inline-flex max-w-full items-center gap-1 truncate rounded-chip bg-surface-selected px-2 py-0.5 text-micro text-info hover:underline"
                >
                  {label} <ExternalLink size={10} className="shrink-0" />
                </a>
              ) : (
                <span
                  key={s.ref}
                  title={title}
                  className={cx(
                    "max-w-full truncate rounded-chip px-2 py-0.5 text-micro",
                    s.linked ? "bg-surface-selected text-muted-foreground" : "bg-muted text-faint-foreground",
                  )}
                >
                  {label}
                  {s.native && !s.linked ? t("（缺失）", " (missing)") : ""}
                </span>
              );
            })}
          </div>
        </Section>
      )}

      {truthSummary && truthCount > 0 && (
        <FoldSection
          title={t(`依赖真相与纯度（${truthCount}）`, `Dependency truth & purity (${truthCount})`)}
          defaultOpen={false}
          trailing={
            <a href="#/features/coverage" className={cx("rounded-chip text-micro text-info hover:underline", FOCUS_RING)}>
              {t("文件覆盖 ↗", "Coverage ↗")}
            </a>
          }
        >
          <ul className="flex flex-col gap-1.5 text-micro">
            {truthSummary.truthFindings.map((f, idx) => (
              <li key={`${f.code}:${idx}`} className={INSET_BOX}>
                <div className="flex flex-wrap items-center gap-1.5">
                  <ToneChip tone={f.severity === "error" ? "fail" : f.severity === "warn" ? "warn" : "info"}>
                    {t(SEV_LABEL[f.severity][0], SEV_LABEL[f.severity][1])}
                  </ToneChip>
                  <span className="font-mono text-foreground">{f.code}</span>
                  {f.waived && <span className="text-faint-foreground">{t("（已豁免）", "(waived)")}</span>}
                </div>
                {f.fix && <p className="mt-1 text-muted-foreground">{f.fix}</p>}
                {f.evidence.slice(0, 2).map((e, i) => (
                  <p key={i} className="mt-0.5 truncate font-mono text-faint-foreground">
                    {e.from}:{e.line} → {e.to}
                  </p>
                ))}
              </li>
            ))}
            {truthSummary.purityFindings.map((f, idx) => (
              <li key={`${f.code}:purity:${idx}`} className="rounded-control border border-destructive/30 bg-fail-tint/40 px-2.5 py-1.5">
                <div className="flex items-center gap-1.5">
                  <ToneChip tone="fail">{t(SEV_LABEL[f.severity][0], SEV_LABEL[f.severity][1])}</ToneChip>
                  <span className="font-mono text-foreground">{purityCodeLabel(f.code)}</span>
                </div>
                <p className="mt-1 text-muted-foreground">{f.detail}</p>
              </li>
            ))}
          </ul>
        </FoldSection>
      )}
    </div>
  );
}

function ReleaseEvidenceGrid({ feature }: { feature: Feature }) {
  const { locale, t } = useLocale();
  const { deploy, baseline, verification, runtime } = feature.release_evidence;
  const at = (ms: number | null | undefined) => (ms ? relativeTime(ms, locale) : "");
  const bWhen = at(baseline?.issued_at_ms ?? baseline?.at_ms);
  const target =
    runtime.target_kind && runtime.target
      ? `${runtime.target_kind}:${runtime.target}`
      : (runtime.scenario ?? "");
  const rWhen = at(runtime.at_ms);
  const rtSuffix = [target, runtime.state === "healthy" && runtime.source !== "none" ? runtime.source : "", rWhen]
    .filter(Boolean)
    .join(" · ");
  const rtDetail = runtime.failures?.length
    ? t(`（${runtime.failures.length} 项失败）`, ` (${runtime.failures.length} failures)`)
    : runtime.detail
      ? t(`（${runtime.detail}）`, ` (${runtime.detail})`)
      : "";
  const rtText =
    runtime.state === "unknown"
      ? runtime.stale
        ? t(`未知（观测已过期${rWhen ? ` · ${rWhen}` : ""}）`, `unknown (observation expired${rWhen ? ` · ${rWhen}` : ""})`)
        : t("未知（无在线观测）", "unknown (no online observation)")
      : `${runtime.state === "red" ? t("异常", "red") : t("正常", "healthy")}${rtDetail}${rtSuffix ? ` · ${rtSuffix}` : ""}`;
  return (
    <dl
      data-release-evidence="true"
      className="grid grid-cols-[auto_1fr] gap-x-2.5 gap-y-1 border-t border-surface-border pt-1.5 font-mono text-micro"
    >
      <dt className="text-faint-foreground">{t("部署版本", "Deploy")}</dt>
      <dd className="min-w-0 truncate text-foreground" title={deploy?.head ?? undefined}>
        {deploy
          ? `#${deploy.event ?? "?"} · ${(deploy.head ?? "").slice(0, 12)}${at(deploy.at_ms) ? ` · ${at(deploy.at_ms)}` : ""}`
          : t("无部署记录", "no deploy record")}
      </dd>
      <dt className="text-faint-foreground">{t("任务线基线", "Baseline")}</dt>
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
          ? `${baseline.commit.slice(0, 12)} · ${baselineTtlLabel(baseline, locale)}${bWhen ? ` · ${bWhen}` : ""}`
          : t("无基线", "no baseline")}
      </dd>
      <dt className="text-faint-foreground">{t("验证状态", "Verification")}</dt>
      <dd className="min-w-0 truncate text-foreground">
        {featureTruthLabel(feature.single_truth.kind, locale)}
        {verification.source !== "none" ? ` · ${verification.source}` : ""}
      </dd>
      <dt className="text-faint-foreground">{t("运行观测", "Runtime")}</dt>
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
        title={runtime.detail ?? (target || undefined)}
      >
        {rtText}
      </dd>
    </dl>
  );
}

function SingleTruthPanel(p: {
  feature: Feature;
  mission: FeatureMission;
  onSelectNode: (nodeId: string) => void;
}) {
  const { feature, mission, onSelectNode } = p;
  const { locale, t } = useLocale();
  const truth = feature.single_truth;
  const rootProof = mission.graph.single_truth_root_proof_hash;
  return (
    <Section
      title={t("单一真值验证", "Single-Truth Verification")}
      icon={
        truth.kind === "unverified_live_drift" ? (
          <ShieldAlert size={12} className="text-destructive" />
        ) : (
          <ShieldCheck size={12} />
        )
      }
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
          <TruthBadge feature={feature} locale={locale} />
          {(truth.kind === "live" || (truth.kind === "unverified_live_drift" && truth.deploy_event > 0)) && (
            <span className={cx("tnum font-mono text-micro", truth.kind === "live" ? "text-success" : "text-warning")}>
              deploy #{truth.deploy_event}
            </span>
          )}
        </div>

        <ReleaseEvidenceGrid feature={feature} />

        {(truth.kind === "verified" || truth.kind === "live") && (
          <dl className="grid grid-cols-[auto_1fr] gap-x-2.5 gap-y-1 font-mono text-micro">
            <dt className="text-faint-foreground">{t("提交", "Commit")}</dt>
            <dd className="min-w-0 truncate text-foreground" title={truth.commit}>{truth.commit}</dd>
            <dt className="text-faint-foreground">{t("证明哈希", "Proof hash")}</dt>
            <dd className="min-w-0 truncate text-foreground" title={truth.proof_hash}>{truth.proof_hash}</dd>
            {rootProof && (
              <>
                <dt className="text-faint-foreground">{t("任务根证明", "Mission root")}</dt>
                <dd className="min-w-0 truncate text-success" title={rootProof}>{rootProof}</dd>
              </>
            )}
          </dl>
        )}

        {truth.kind === "verified" && (
          <p className="text-micro text-muted-foreground">
            {t(
              "链式证明已通过验证，等待与生产部署锚点对齐。",
              "Cryptographic chain proof verified; awaiting matching live deploy anchor.",
            )}
          </p>
        )}

        {truth.kind === "unverified_live_drift" && (
          <div data-drift-warning="true" className="flex flex-col gap-1 text-micro text-destructive">
            <p className="font-medium text-warning">
              {t(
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
                {t("缺证原因：", "Missing evidence: ")}
                {evidenceGapLabel(truth.cause, locale)}
              </p>
            )}
            <p className="text-muted-foreground">{humanizeTruthReason(truth.reason, locale)}</p>
            {truth.cause && (
              <p className="text-foreground" data-evidence-next-step="true">
                {t("下一步：", "Next: ")}
                {evidenceGapNextStep(truth.cause, locale, truth.next_step)}
              </p>
            )}
            {(
              [
                [truth.missing_children, "miss", t("未验子项：", "Missing children:")],
                [truth.unverified_dependencies, "dep", t("未验依赖：", "Unverified deps:")],
              ] as const
            ).map(
              ([ids, prefix, label]) =>
                ids &&
                ids.length > 0 && (
                  <div key={prefix} className="flex flex-wrap items-center gap-1">
                    <span className="text-faint-foreground">{label}</span>
                    {ids.map((id) => (
                      <button
                        key={`${prefix}:${id}`}
                        type="button"
                        onClick={() => onSelectNode(id)}
                        className={cx(
                          "rounded-chip bg-wait-tint px-1.5 py-px font-mono text-micro text-warning hover:underline",
                          FOCUS_RING,
                        )}
                      >
                        {id}
                      </button>
                    ))}
                  </div>
                ),
            )}
          </div>
        )}

        {truth.kind === "undefined" && (
          <p className="text-micro text-muted-foreground">{featureTruthBlurb("undefined", locale)}</p>
        )}
      </div>
    </Section>
  );
}

function GroupDetailBody(p: {
  mission: FeatureMission;
  node: MindMapTreeNode;
  tree: FeatureMindMapTree;
  onSelectNode: (nodeId: string) => void;
}) {
  const { mission, node, tree, onSelectNode } = p;
  const { locale, t } = useLocale();
  const counts = node.nodeKind === "mission" ? mission.graph.single_truth_counts : node.truthCounts;
  const rootProof = node.nodeKind === "mission" ? mission.graph.single_truth_root_proof_hash : null;
  return (
    <div className="flex flex-col gap-4">
      <Section title={t("单一真值分布", "By single truth")}>
        <div className="grid grid-cols-2 gap-1.5">
          {FEATURE_TRUTH_KINDS.map((kind) => {
            const driftAlert = kind === "unverified_live_drift" && counts[kind] > 0;
            return (
              <div
                key={kind}
                className={cx(
                  "flex items-center justify-between rounded-control border px-2.5 py-1.5 text-caption",
                  driftAlert ? "border-destructive/35 bg-fail-tint" : "border-surface-border bg-page-canvas",
                )}
              >
                <span className={cx("inline-flex items-center gap-1.5", driftAlert ? "font-medium text-destructive" : "text-muted-foreground")}>
                  <span className={cx("size-2 rounded-full", TRUTH_INFO[kind].dot)} />
                  {featureTruthLabel(kind, locale)}
                </span>
                <span className="tnum font-medium text-foreground">{counts[kind]}</span>
              </div>
            );
          })}
        </div>
        {rootProof && (
          <p className={cx("mt-1 truncate font-mono text-micro text-success", INSET_BOX)} title={rootProof}>
            {t("任务根证明：", "Root proof: ")}
            {rootProof}
          </p>
        )}
      </Section>

      <Section title={t(`分支（${node.children.length}）`, `Branches (${node.children.length})`)}>
        <div className="flex flex-col gap-1">
          {node.children.map((cid) => {
            const child = tree.nodes[cid];
            if (!child) return null;
            return (
              <button
                key={cid}
                type="button"
                onClick={() => onSelectNode(cid)}
                className={cx("flex items-center justify-between gap-2 text-left text-caption hover:bg-surface-hover", INSET_BOX, FOCUS_RING)}
              >
                <span className="flex min-w-0 items-center gap-1.5">
                  {child.feature && (
                    <span className={cx("size-2 shrink-0 rounded-full", TRUTH_INFO[child.feature.single_truth.kind].dot)} />
                  )}
                  <span className="truncate text-foreground">{mindMapNodeTitle(child, locale)}</span>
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
      </Section>
    </div>
  );
}

function landingText(feature: Feature, locale: FeatureLocale): string {
  const landing = feature.evidence.landings.reduce<FeatureLanding | null>(
    (best, l) => (!best || (l.at_ms ?? 0) > (best.at_ms ?? 0) ? l : best),
    null,
  );
  if (!landing) return locale === "zh" ? "尚未落地" : "not landed";
  return landingLabel(landing, landing.at_ms ? relativeTime(landing.at_ms, locale) : "", locale);
}

function reviewText(task: FeatureTask, locale: FeatureLocale): string {
  const gate = task.review.last_gate;
  if (task.review.sent_back) return tr(locale, "已打回", "sent back");
  if (task.review.accepted) {
    return gate
      ? tr(locale, `门禁 ${verdictLabel(gate.verdict, locale)}`, `gate ${gate.verdict}`)
      : tr(locale, `第 ${task.revisions} 版通过`, `accepted at revision ${task.revisions}`);
  }
  return gate
    ? `${verdictLabel(gate.verdict, locale)}${gate.reason ? `: ${gate.reason}` : ""}`
    : taskStateLabel(task.state, locale);
}

const deployTitle = (d: FeatureDeploy | null): string | undefined =>
  d
    ? [d.head && `head ${d.head}`, d.by && `by ${d.by}`, d.at_ms && clockTime(d.at_ms), d.reason || null]
        .filter(Boolean)
        .join("\n")
    : undefined;
