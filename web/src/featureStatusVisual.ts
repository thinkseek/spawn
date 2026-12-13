// Pure visual status derivation, plain-language truth diagnosis, and domain
// landscape matrix helpers for `#/features`.
//
// Zero React or DOM imports so node --test runs these directly and keeps every
// visual summary anchored strictly to server-owned `single_truth` fields.

import type {
  EvidenceBaseline,
  EvidenceGapKind,
  Feature,
  FeatureLocale,
  FeatureMission,
  FeatureTruthKind,
  SingleTruthCounts,
} from "./features.ts";
import { featureTitle } from "./features.ts";
import { buildFeatureMindMapTree } from "./featuresGraph.ts";
import type { MindMapTreeNode, RelationIndex } from "./featuresGraph.ts";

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

interface MissionStatusSummary {
  verdict: MissionStatusVerdictKind;
  total: number;
  counts: SingleTruthCounts;
  livePct: number;
  verifiedPlusLivePct: number;
  badgeZh: string;
  badgeEn: string;
  headlineZh: string;
  headlineEn: string;
  segments: TruthBarSegment[];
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
  ["live deployment lacks cryptographic verification proof", "线上部署缺少加密验证证明（未验漂移）"],
  ["missing or malformed single_truth payload", "缺少单一真值状态数据"],
  ["unproven", "尚未完成当前基线验证证明"],
];

/** One missing-evidence cause, its card label and the next action that would
 *  prove the feature. Server `next_step` text is the English fallback. */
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
    nextEn: "Re-run the trusted gate verifier on the deployed commit to issue a fresh signed baseline.",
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
    nextEn: "Prove the named dependencies and children first; this feature inherits their evidence.",
  },
  verification_unavailable: {
    labelZh: "验证不可用",
    labelEn: "Verification unavailable",
    nextZh: "配置 SPAWN_TRUST_ANCHORS_FILE，使密码学验链可以运行。",
    nextEn: "Configure SPAWN_TRUST_ANCHORS_FILE so cryptographic chain verification can run.",
  },
};

export function evidenceGapLabel(cause: EvidenceGapKind, locale: FeatureLocale): string {
  const text = EVIDENCE_GAP_TEXT[cause];
  return locale === "zh" ? text.labelZh : text.labelEn;
}

export function evidenceGapNextStep(
  cause: EvidenceGapKind,
  locale: FeatureLocale,
  serverNextStep?: string,
): string {
  const text = EVIDENCE_GAP_TEXT[cause];
  if (locale === "zh") return text.nextZh;
  return serverNextStep?.trim() || text.nextEn;
}

/** Shared localized label for a baseline's signing / TTL freshness state. */
export function baselineTtlLabel(
  baseline: Pick<EvidenceBaseline, "signed" | "ttl_state">,
  locale: FeatureLocale,
): string {
  switch (baseline.ttl_state) {
    case "expired":
      return locale === "zh" ? "签核过期" : "expired";
    case "missing_timestamp":
      return locale === "zh" ? "缺签发时间" : "no timestamp";
    case "rollback_grace":
      return locale === "zh" ? "回滚宽限" : "rollback grace";
    default:
      return baseline.signed
        ? locale === "zh"
          ? "已签核"
          : "signed"
        : locale === "zh"
          ? "未签核"
          : "unsigned";
  }
}

/** Translate common server-emitted `single_truth.reason` strings into natural
 * Chinese while keeping unknown technical reasons intact. */
export function humanizeTruthReason(reason: string, locale: FeatureLocale): string {
  const trimmed = reason.trim();
  if (!trimmed || locale !== "zh") return trimmed;
  const lower = trimmed.toLowerCase();
  for (const [needle, zh] of KNOWN_REASON_ZH) {
    if (lower === needle) return zh;
  }
  const depsPrefix = "unverified dependencies:";
  if (lower.startsWith(depsPrefix)) {
    return `存在未验证的上游依赖：${trimmed.slice(depsPrefix.length).trim()}`;
  }
  const childPrefix = "unproven children:";
  if (lower.startsWith(childPrefix)) {
    return `存在待证明的子能力：${trimmed.slice(childPrefix.length).trim()}`;
  }
  return trimmed;
}

function dominantUnprovenReason(features: ReadonlyArray<Feature>): string | null {
  const tally = new Map<string, number>();
  for (const f of features) {
    if (f.single_truth.kind !== "unproven") continue;
    const key = f.single_truth.reason.trim();
    if (!key) continue;
    tally.set(key, (tally.get(key) ?? 0) + 1);
  }
  let topReason: string | null = null;
  let topCount = 0;
  for (const [reason, count] of tally.entries()) {
    if (count > topCount) {
      topReason = reason;
      topCount = count;
    }
  }
  return topReason;
}

function shortCommit(head: string | null | undefined): string | null {
  if (!head) return null;
  const trimmed = head.trim();
  return trimmed ? trimmed.slice(0, 8) : null;
}

/** Summarize a mission's current state into a verdict pill, proportional bar
 * segments, and one-line plain-language diagnostic headline. */
export function deriveMissionStatusSummary(mission: FeatureMission): MissionStatusSummary {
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

  let verdict: MissionStatusVerdictKind;
  if (total === 0) {
    verdict = "empty";
  } else if (counts.unverified_live_drift > 0) {
    verdict = "drift";
  } else if (mission.blocker !== null || mission.counts.blocked > 0 || mission.halted !== null) {
    verdict = "blocked";
  } else if (counts.undefined === total) {
    verdict = "undefined_only";
  } else if (counts.live === total) {
    verdict = "all_live";
  } else if (counts.live > 0) {
    verdict = "partial_live";
  } else {
    verdict = "baseline_pending";
  }

  const segments = truthSegmentWidths(counts);

  const baselineShort = shortCommit(mission.baseline ?? mission.mapping.head);
  const unprovenHint = dominantUnprovenReason(mission.features);
  const rejectionNoteZh =
    mission.gate_rejections > 0 ? `，近期门禁驳回 ${mission.gate_rejections} 次` : "";
  const rejectionNoteEn =
    mission.gate_rejections > 0 ? `, ${mission.gate_rejections} recent gate rejection(s)` : "";

  let badgeZh: string;
  let badgeEn: string;
  let headlineZh: string;
  let headlineEn: string;

  switch (verdict) {
    case "empty":
      badgeZh = "暂无能力";
      badgeEn = "No capabilities";
      headlineZh = "当前任务尚未注册任何能力项。";
      headlineEn = "No capabilities are registered for this mission yet.";
      break;
    case "drift":
      badgeZh = `未验漂移 ${counts.unverified_live_drift} 项`;
      badgeEn = `${counts.unverified_live_drift} drift`;
      headlineZh = `${baselineShort ? `基线 ${baselineShort}：` : ""}检测到 ${counts.unverified_live_drift} 项线上部署缺少加密验证证明（已上线 ${counts.live}/${total}，已验证 ${counts.verified}）${rejectionNoteZh}。`;
      headlineEn = `${baselineShort ? `Baseline ${baselineShort}: ` : ""}${counts.unverified_live_drift} capability live without cryptographic proof (Live ${counts.live}/${total}, Verified ${counts.verified})${rejectionNoteEn}.`;
      break;
    case "blocked":
      badgeZh = "推进受阻";
      badgeEn = "Blocked";
      headlineZh = `${baselineShort ? `基线 ${baselineShort}：` : ""}当前存在阻塞项或主干异常（已上线 ${counts.live}/${total}，已验证 ${counts.verified}，待证明 ${counts.unproven}）${rejectionNoteZh}。`;
      headlineEn = `${baselineShort ? `Baseline ${baselineShort}: ` : ""}mission has an active blocker (Live ${counts.live}/${total}, Verified ${counts.verified}, Unproven ${counts.unproven})${rejectionNoteEn}.`;
      break;
    case "undefined_only":
      badgeZh = "纯目标规约";
      badgeEn = "Unverified specs";
      headlineZh = `共 ${total} 项规划能力，尚未接入代码验证规约（无代码依赖校验）。`;
      headlineEn = `${total} planned capabilities with no code verification specs attached.`;
      break;
    case "all_live":
      badgeZh = `全量上线 ${livePct}%`;
      badgeEn = `All Live (${livePct}%)`;
      headlineZh = `${baselineShort ? `基线 ${baselineShort}：` : ""}全部 ${total} 项能力均已通过加密链路验证并锚定线上部署。`;
      headlineEn = `${baselineShort ? `Baseline ${baselineShort}: ` : ""}all ${total} capabilities are cryptographically verified and Live.`;
      break;
    case "partial_live":
      badgeZh = `已上线 ${livePct}%`;
      badgeEn = `${livePct}% Live`;
      headlineZh = `${baselineShort ? `基线 ${baselineShort}：` : ""}${counts.live}/${total} 项已加密上线${counts.verified > 0 ? `，${counts.verified} 项已验证待上线` : ""}${counts.unproven > 0 ? `，${counts.unproven} 项待证明` : ""}${rejectionNoteZh}。`;
      headlineEn = `${baselineShort ? `Baseline ${baselineShort}: ` : ""}${counts.live}/${total} Live${counts.verified > 0 ? `, ${counts.verified} Verified pending deploy` : ""}${counts.unproven > 0 ? `, ${counts.unproven} Unproven` : ""}${rejectionNoteEn}.`;
      break;
    case "baseline_pending":
      badgeZh = counts.verified > 0 ? `仅 ${counts.verified}/${total} 已验` : "全部待证明";
      badgeEn = counts.verified > 0 ? `${counts.verified}/${total} verified` : "Awaiting proof";
      headlineZh = `${baselineShort ? `基线 ${baselineShort}：` : ""}${counts.verified} 项已验证、0 项锚定上线，其余 ${counts.unproven} 项待证明${unprovenHint ? `（主因：${humanizeTruthReason(unprovenHint, "zh")}）` : ""}${rejectionNoteZh}。`;
      headlineEn = `${baselineShort ? `Baseline ${baselineShort}: ` : ""}${counts.verified} Verified, 0 anchored Live, ${counts.unproven} Unproven${unprovenHint ? ` (${unprovenHint})` : ""}${rejectionNoteEn}.`;
      break;
  }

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
    segments,
  };
}

function collectLeafFeatures(
  nodeId: string,
  nodes: Readonly<Record<string, MindMapTreeNode>>,
): Feature[] {
  const result: Feature[] = [];
  const seen = new Set<string>();
  const visit = (id: string): void => {
    if (seen.has(id)) return;
    seen.add(id);
    const node = nodes[id];
    if (!node) return;
    if (node.children.length === 0 && node.feature) {
      result.push(node.feature);
      return;
    }
    if (node.feature && node.feature.kind !== "domain") {
      result.push(node.feature);
    }
    for (const childId of node.children) {
      visit(childId);
    }
  };
  const root = nodes[nodeId];
  if (!root) return result;
  for (const childId of root.children) {
    visit(childId);
  }
  if (result.length === 0 && root.feature) {
    result.push(root.feature);
  }
  return result;
}

const TRUTH_ATTENTION_RANK: Record<FeatureTruthKind, number> = {
  unverified_live_drift: 0,
  verified: 1,
  unproven: 2,
  live: 3,
  undefined: 4,
};

/** Group capabilities by domain (or cluster) for the above-the-fold status matrix. */
export function buildDomainLandscape(mission: FeatureMission): DomainLandscapeGroup[] {
  if (mission.features.length === 0) return [];
  const tree = buildFeatureMindMapTree(mission);
  const root = tree.nodes[tree.rootId];
  if (!root) return [];

  const groups: DomainLandscapeGroup[] = [];
  const ungroupedRoots: Feature[] = [];

  for (const childId of root.children) {
    const child = tree.nodes[childId];
    if (!child) continue;
    if (child.nodeKind === "feature" && child.feature && child.children.length === 0) {
      ungroupedRoots.push(child.feature);
      continue;
    }
    const items = collectLeafFeatures(childId, tree.nodes);
    if (items.length === 0) continue;
    groups.push(toLandscapeGroup(childId, child.feature, child.title, items));
  }

  if (ungroupedRoots.length > 0) {
    groups.push({
      id: "group:general",
      titleZh: "其他独立能力",
      titleEn: "Standalone capabilities",
      ...summarizeGroupItems(ungroupedRoots),
    });
  }

  // Fallback if everything was top-level without clusters.
  if (groups.length === 0 && mission.features.length > 0) {
    groups.push({
      id: "group:all",
      titleZh: "全部能力",
      titleEn: "All capabilities",
      ...summarizeGroupItems(mission.features),
    });
  }

  groups.sort((a, b) => {
    const aAlert = a.counts.unverified_live_drift + a.blockedCount;
    const bAlert = b.counts.unverified_live_drift + b.blockedCount;
    if (aAlert !== bAlert) return bAlert - aAlert;
    const aActive = a.counts.verified + a.counts.live > 0 ? 1 : 0;
    const bActive = b.counts.verified + b.counts.live > 0 ? 1 : 0;
    if (aActive !== bActive) return bActive - aActive;
    if (a.counts.verified !== b.counts.verified) return b.counts.verified - a.counts.verified;
    if (a.total !== b.total) return b.total - a.total;
    return a.id.localeCompare(b.id);
  });

  return groups;
}

function summarizeGroupItems(items: ReadonlyArray<Feature>): {
  features: Feature[];
  counts: SingleTruthCounts;
  blockedCount: number;
  total: number;
} {
  const counts: SingleTruthCounts = {
    undefined: 0,
    unproven: 0,
    verified: 0,
    live: 0,
    unverified_live_drift: 0,
  };
  let blockedCount = 0;
  for (const item of items) {
    counts[item.single_truth.kind] += 1;
    if (item.blocked !== null) blockedCount += 1;
  }
  const sorted = [...items].sort((a, b) => {
    const aBlocked = a.blocked !== null ? 0 : 1;
    const bBlocked = b.blocked !== null ? 0 : 1;
    if (aBlocked !== bBlocked) return aBlocked - bBlocked;
    const truthDiff =
      TRUTH_ATTENTION_RANK[a.single_truth.kind] - TRUTH_ATTENTION_RANK[b.single_truth.kind];
    if (truthDiff !== 0) return truthDiff;
    return (
      featureTitle(a, "zh").localeCompare(featureTitle(b, "zh")) || a.id.localeCompare(b.id)
    );
  });
  return { features: sorted, counts, blockedCount, total: sorted.length };
}

function toLandscapeGroup(
  id: string,
  feature: Feature | null,
  fallbackTitle: string,
  items: ReadonlyArray<Feature>,
): DomainLandscapeGroup {
  const titleEn = feature?.title ?? fallbackTitle;
  const titleZh =
    feature?.title_zh ??
    (titleEn === "General Capabilities" ? "通用能力" : titleEn);
  return {
    id,
    titleZh,
    titleEn,
    ...summarizeGroupItems(items),
  };
}

/** Direct prerequisite (`upstreamIds`) and unlocked dependent (`downstreamIds`)
 * sets for a selected capability, matching `ActiveSpineView`'s edge semantics. */
export function directDependencyRoles(
  selectedId: string | null,
  relationIndex: RelationIndex,
): { upstreamIds: Set<string>; downstreamIds: Set<string> } {
  const upstreamIds = new Set<string>();
  const downstreamIds = new Set<string>();
  if (!selectedId) return { upstreamIds, downstreamIds };

  for (const rel of relationIndex.outgoing[selectedId] ?? []) {
    if (rel.target === selectedId) continue;
    if (rel.kind === "depends_on") upstreamIds.add(rel.target);
    else if (rel.kind === "blocks") downstreamIds.add(rel.target);
  }
  for (const rel of relationIndex.incoming[selectedId] ?? []) {
    if (rel.source === selectedId) continue;
    if (rel.kind === "depends_on") downstreamIds.add(rel.source);
    else if (rel.kind === "blocks") upstreamIds.add(rel.source);
  }
  return { upstreamIds, downstreamIds };
}

/** Compact layer-bar distribution fractions (percentages summing <= 100%). */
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
