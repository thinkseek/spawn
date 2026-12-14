import {
  emptySingleTruthCounts,
  featureTitle,
  type EvidenceBaseline,
  type EvidenceGapKind,
  type Feature,
  type FeatureLocale,
  type FeatureMission,
  type FeatureTruthKind,
  type SingleTruthCounts,
} from "./features.ts";
import {
  buildFeatureMindMapTree,
  type MindMapTreeNode,
  type RelationIndex,
} from "./featuresGraph.ts";

export type MissionStatusVerdictKind =
  | "drift"
  | "blocked"
  | "all_live"
  | "partial_live"
  | "baseline_pending"
  | "undefined_only"
  | "empty";

interface TruthBarSegment {
  kind: FeatureTruthKind;
  count: number;
  pct: number;
}

export interface DomainLandscapeGroup {
  id: string;
  titleZh: string;
  titleEn: string;
  features: Feature[];
  counts: SingleTruthCounts;
  blockedCount: number;
  total: number;
}

export const TRUTH_BAR_TONE: Record<FeatureTruthKind, string> = {
  live: "bg-ok-mark",
  verified: "bg-info",
  unproven: "bg-wait-mark",
  unverified_live_drift: "bg-fail-mark",
  undefined: "bg-line-strong",
};

const KNOWN_REASON_ZH: ReadonlyArray<readonly [string, string]> = [
  ["no cryptographically verified task for feature", "尚无通过加密链路验证的任务或基线签核"],
  [
    "live deployment lacks cryptographic verification proof",
    "线上部署缺少加密验证证明（未验漂移）",
  ],
  ["missing or malformed single_truth payload", "缺少单一真值状态数据"],
  ["unproven", "尚未完成当前基线验证证明"],
];

const EVIDENCE_GAP_TEXT: Record<
  EvidenceGapKind,
  { labelZh: string; labelEn: string; nextZh: string; nextEn: string }
> = {
  missing_signature: {
    labelZh: "缺少签核",
    labelEn: "No signature",
    nextZh: "在部署提交上运行受信验证端，并保存其签核基线。",
    nextEn: "Run the trusted gate verifier on the deployed commit and store its signed baseline.",
  },
  stale_signature: {
    labelZh: "签核过期",
    labelEn: "Stale signature",
    nextZh: "在部署提交上重新运行受信验证端以签发新基线（旧提交或已超 TTL 的签名不证明本次部署）。",
    nextEn:
      "Re-run the trusted gate verifier on the deployed commit to issue a fresh signed baseline.",
  },
  untrusted_signature: {
    labelZh: "签核不受信",
    labelEn: "Untrusted signature",
    nextZh: "保存由受信验证端为部署提交签名的基线；不可信签名不得提升为已上线。",
    nextEn: "Store a baseline signed by a trusted gate verifier for the deployed commit.",
  },
  chain_broken: {
    labelZh: "证据链断裂",
    labelEn: "Broken chain",
    nextZh: "重新验证被拒绝任务的链路，并携带有效证明重新落地。",
    nextEn: "Re-verify the rejected task's chain and re-land it with a valid proof.",
  },
  verification_failed: {
    labelZh: "校验失败",
    labelEn: "Check failed",
    nextZh: "修复失败的检查，再运行受信验证端并签署新基线。",
    nextEn: "Fix the failing check, then re-run the trusted verifier and sign a new baseline.",
  },
  dependency_unverified: {
    labelZh: "依赖未验证",
    labelEn: "Dependency unproven",
    nextZh: "先证明所列依赖与子能力，本能力会继承它们的证据。",
    nextEn:
      "Prove the named dependencies and children first; this feature inherits their evidence.",
  },
  verification_unavailable: {
    labelZh: "验证不可用",
    labelEn: "Verification unavailable",
    nextZh: "配置 SPAWN_TRUST_ANCHORS_FILE，使密码学验链可以运行。",
    nextEn: "Configure SPAWN_TRUST_ANCHORS_FILE so cryptographic chain verification can run.",
  },
};

export const evidenceGapLabel = (cause: EvidenceGapKind, locale: FeatureLocale): string =>
  locale === "zh" ? EVIDENCE_GAP_TEXT[cause].labelZh : EVIDENCE_GAP_TEXT[cause].labelEn;

export const evidenceGapNextStep = (
  cause: EvidenceGapKind,
  locale: FeatureLocale,
  serverNextStep?: string,
): string =>
  locale === "zh"
    ? EVIDENCE_GAP_TEXT[cause].nextZh
    : serverNextStep?.trim() || EVIDENCE_GAP_TEXT[cause].nextEn;

export function baselineTtlLabel(
  baseline: Pick<EvidenceBaseline, "signed" | "ttl_state">,
  locale: FeatureLocale,
): string {
  const zh = locale === "zh";
  switch (baseline.ttl_state) {
    case "expired":
      return zh ? "签核过期" : "expired";
    case "missing_timestamp":
      return zh ? "缺签发时间" : "no timestamp";
    case "rollback_grace":
      return zh ? "回滚宽限" : "rollback grace";
    default:
      return baseline.signed ? (zh ? "已签核" : "signed") : zh ? "未签核" : "unsigned";
  }
}

export function humanizeTruthReason(reason: string, locale: FeatureLocale): string {
  const trimmed = reason.trim();
  if (!trimmed || locale !== "zh") return trimmed;
  const lower = trimmed.toLowerCase();
  for (const [needle, zh] of KNOWN_REASON_ZH) if (lower === needle) return zh;
  if (lower.startsWith("unverified dependencies:"))
    return `存在未验证的上游依赖：${trimmed.slice(24).trim()}`;
  if (lower.startsWith("unproven children:"))
    return `存在待证明的子能力：${trimmed.slice(18).trim()}`;
  return trimmed;
}

function dominantUnprovenReason(features: ReadonlyArray<Feature>): string | null {
  const tally = new Map<string, number>();
  for (const f of features) {
    if (f.single_truth.kind !== "unproven") continue;
    const key = f.single_truth.reason.trim();
    if (key) tally.set(key, (tally.get(key) ?? 0) + 1);
  }
  let top: string | null = null;
  let topN = 0;
  for (const [r, n] of tally) {
    if (n > topN) {
      top = r;
      topN = n;
    }
  }
  return top;
}

export function deriveMissionStatusSummary(mission: FeatureMission) {
  const counts = mission.graph.single_truth_counts;
  const total =
    counts.live +
    counts.verified +
    counts.unproven +
    counts.unverified_live_drift +
    counts.undefined;
  const denom = Math.max(total, 1);
  const livePct = total > 0 ? Math.round((counts.live / denom) * 100) : 0;
  const verifiedPlusLivePct =
    total > 0 ? Math.round(((counts.live + counts.verified) / denom) * 100) : 0;

  const verdict: MissionStatusVerdictKind =
    total === 0
      ? "empty"
      : counts.unverified_live_drift > 0
        ? "drift"
        : mission.blocker !== null || mission.counts.blocked > 0 || mission.halted !== null
          ? "blocked"
          : counts.undefined === total
            ? "undefined_only"
            : counts.live === total
              ? "all_live"
              : counts.live > 0
                ? "partial_live"
                : "baseline_pending";

  const base = (mission.baseline ?? mission.mapping.head)?.trim().slice(0, 8) || null;
  const baseZh = base ? `基线 ${base}：` : "";
  const baseEn = base ? `Baseline ${base}: ` : "";
  const rejZh = mission.gate_rejections > 0 ? `，近期门禁驳回 ${mission.gate_rejections} 次` : "";
  const rejEn =
    mission.gate_rejections > 0 ? `, ${mission.gate_rejections} recent gate rejection(s)` : "";
  const hint = dominantUnprovenReason(mission.features);

  const textByVerdict: Record<MissionStatusVerdictKind, [string, string, string, string]> = {
    empty: [
      "暂无能力",
      "No capabilities",
      "当前任务尚未注册任何能力项。",
      "No capabilities are registered for this mission yet.",
    ],
    drift: [
      `未验漂移 ${counts.unverified_live_drift} 项`,
      `${counts.unverified_live_drift} drift`,
      `${baseZh}检测到 ${counts.unverified_live_drift} 项线上部署缺少加密验证证明（已上线 ${counts.live}/${total}，已验证 ${counts.verified}）${rejZh}。`,
      `${baseEn}${counts.unverified_live_drift} capability live without cryptographic proof (Live ${counts.live}/${total}, Verified ${counts.verified})${rejEn}.`,
    ],
    blocked: [
      "推进受阻",
      "Blocked",
      `${baseZh}当前存在阻塞项或主干异常（已上线 ${counts.live}/${total}，已验证 ${counts.verified}，待证明 ${counts.unproven}）${rejZh}。`,
      `${baseEn}mission has an active blocker (Live ${counts.live}/${total}, Verified ${counts.verified}, Unproven ${counts.unproven})${rejEn}.`,
    ],
    undefined_only: [
      "纯目标规约",
      "Unverified specs",
      `共 ${total} 项规划能力，尚未接入代码验证规约（无代码依赖校验）。`,
      `${total} planned capabilities with no code verification specs attached.`,
    ],
    all_live: [
      `全量上线 ${livePct}%`,
      `All Live (${livePct}%)`,
      `${baseZh}全部 ${total} 项能力均已通过加密链路验证并锚定线上部署。`,
      `${baseEn}all ${total} capabilities are cryptographically verified and Live.`,
    ],
    partial_live: [
      `已上线 ${livePct}%`,
      `${livePct}% Live`,
      `${baseZh}${counts.live}/${total} 项已加密上线${counts.verified > 0 ? `，${counts.verified} 项已验证待上线` : ""}${counts.unproven > 0 ? `，${counts.unproven} 项待证明` : ""}${rejZh}。`,
      `${baseEn}${counts.live}/${total} Live${counts.verified > 0 ? `, ${counts.verified} Verified pending deploy` : ""}${counts.unproven > 0 ? `, ${counts.unproven} Unproven` : ""}${rejEn}.`,
    ],
    baseline_pending: [
      counts.verified > 0 ? `仅 ${counts.verified}/${total} 已验` : "全部待证明",
      counts.verified > 0 ? `${counts.verified}/${total} verified` : "Awaiting proof",
      `${baseZh}${counts.verified} 项已验证、0 项锚定上线，其余 ${counts.unproven} 项待证明${hint ? `（主因：${humanizeTruthReason(hint, "zh")}）` : ""}${rejZh}。`,
      `${baseEn}${counts.verified} Verified, 0 anchored Live, ${counts.unproven} Unproven${hint ? ` (${hint})` : ""}${rejEn}.`,
    ],
  };

  const [badgeZh, badgeEn, headlineZh, headlineEn] = textByVerdict[verdict];
  return {
    verdict,
    total,
    counts,
    livePct,
    verifiedPlusLivePct,
    badgeZh,
    badgeEn,
    headlineZh,
    headlineEn,
    segments: truthSegmentWidths(counts),
  };
}

function collectLeafFeatures(
  nodeId: string,
  nodes: Readonly<Record<string, MindMapTreeNode>>,
): Feature[] {
  const result: Feature[] = [];
  const seen = new Set<string>();
  const visit = (id: string) => {
    if (seen.has(id)) return;
    seen.add(id);
    const n = nodes[id];
    if (!n) return;
    if (n.children.length === 0 && n.feature) {
      result.push(n.feature);
      return;
    }
    if (n.feature && n.feature.kind !== "domain") result.push(n.feature);
    for (const c of n.children) visit(c);
  };
  const root = nodes[nodeId];
  if (!root) return result;
  for (const c of root.children) visit(c);
  if (result.length === 0 && root.feature) result.push(root.feature);
  return result;
}

const TRUTH_ATTENTION_RANK: Record<FeatureTruthKind, number> = {
  unverified_live_drift: 0,
  verified: 1,
  unproven: 2,
  live: 3,
  undefined: 4,
};

function summarizeGroupItems(items: ReadonlyArray<Feature>) {
  const counts = emptySingleTruthCounts();
  let blockedCount = 0;
  for (const item of items) {
    counts[item.single_truth.kind] += 1;
    if (item.blocked !== null) blockedCount += 1;
  }
  const features = [...items].sort(
    (a, b) =>
      (a.blocked !== null ? 0 : 1) - (b.blocked !== null ? 0 : 1) ||
      TRUTH_ATTENTION_RANK[a.single_truth.kind] - TRUTH_ATTENTION_RANK[b.single_truth.kind] ||
      featureTitle(a, "zh").localeCompare(featureTitle(b, "zh")) ||
      a.id.localeCompare(b.id),
  );
  return { features, counts, blockedCount, total: features.length };
}

export function buildDomainLandscape(mission: FeatureMission): DomainLandscapeGroup[] {
  if (mission.features.length === 0) return [];
  const tree = buildFeatureMindMapTree(mission);
  const root = tree.nodes[tree.rootId];
  if (!root) return [];

  const groups: DomainLandscapeGroup[] = [];
  const ungrouped: Feature[] = [];
  for (const childId of root.children) {
    const child = tree.nodes[childId];
    if (!child) continue;
    if (child.nodeKind === "feature" && child.feature && child.children.length === 0) {
      ungrouped.push(child.feature);
      continue;
    }
    const items = collectLeafFeatures(childId, tree.nodes);
    if (!items.length) continue;
    const titleEn = child.feature?.title ?? child.title;
    const titleZh =
      child.feature?.title_zh ?? (titleEn === "General Capabilities" ? "通用能力" : titleEn);
    groups.push({ id: childId, titleZh, titleEn, ...summarizeGroupItems(items) });
  }
  if (ungrouped.length) {
    groups.push({
      id: "group:general",
      titleZh: "其他独立能力",
      titleEn: "Standalone capabilities",
      ...summarizeGroupItems(ungrouped),
    });
  }
  if (groups.length === 0) {
    groups.push({
      id: "group:all",
      titleZh: "全部能力",
      titleEn: "All capabilities",
      ...summarizeGroupItems(mission.features),
    });
  }
  return groups.sort(
    (a, b) =>
      b.counts.unverified_live_drift +
        b.blockedCount -
        (a.counts.unverified_live_drift + a.blockedCount) ||
      (b.counts.verified + b.counts.live > 0 ? 1 : 0) -
        (a.counts.verified + a.counts.live > 0 ? 1 : 0) ||
      b.counts.verified - a.counts.verified ||
      b.total - a.total ||
      a.id.localeCompare(b.id),
  );
}

export function directDependencyRoles(selectedId: string | null, relationIndex: RelationIndex) {
  const upstreamIds = new Set<string>();
  const downstreamIds = new Set<string>();
  if (!selectedId) return { upstreamIds, downstreamIds };
  for (const r of relationIndex.outgoing[selectedId] ?? []) {
    if (r.target === selectedId) continue;
    if (r.kind === "depends_on") upstreamIds.add(r.target);
    else if (r.kind === "blocks") downstreamIds.add(r.target);
  }
  for (const r of relationIndex.incoming[selectedId] ?? []) {
    if (r.source === selectedId) continue;
    if (r.kind === "depends_on") downstreamIds.add(r.source);
    else if (r.kind === "blocks") upstreamIds.add(r.source);
  }
  return { upstreamIds, downstreamIds };
}

export function truthSegmentWidths(counts: SingleTruthCounts): TruthBarSegment[] {
  const total =
    counts.live +
    counts.verified +
    counts.unproven +
    counts.unverified_live_drift +
    counts.undefined;
  if (total <= 0) return [];
  const kinds: FeatureTruthKind[] = [
    "live",
    "verified",
    "unproven",
    "unverified_live_drift",
    "undefined",
  ];
  return kinds
    .filter((kind) => counts[kind] > 0)
    .map((kind) => ({
      kind,
      count: counts[kind],
      pct: Math.round((counts[kind] / total) * 1000) / 10,
    }));
}
