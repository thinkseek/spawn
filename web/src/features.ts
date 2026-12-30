import { peekApi, readApi } from "./api.ts";
import { normalizeAdtContract } from "./objectiveAdt.ts";

export { normalizeAdtContract } from "./objectiveAdt.ts";
export type { ObjectiveAdtContract } from "./objectiveAdt.ts";
import {
  isRecord,
  readBool as bool,
  readEnum as pick,
  readEnumOrNull as pickNull,
  readList as list,
  readNumber as num,
  readObject as obj,
  readOptionalNumber as optNum,
  readOptionalText as optText,
  readStrings as strings,
  readText as text,
  wEnum,
  wList,
  wMapList,
  wObj,
  wOpt,
  wOptEnum,
  wOptObj,
  wStr,
} from "./wire.ts";

export const STATES = ["planned", "implemented", "verified", "live"] as const;
export type FeatureState = (typeof STATES)[number];

export const FEATURE_TRUTH_KINDS = [
  "undefined",
  "unproven",
  "verified",
  "live",
  "unverified_live_drift",
] as const;
export type FeatureTruthKind = (typeof FEATURE_TRUTH_KINDS)[number];

export const EVIDENCE_GAPS = [
  "missing_signature",
  "stale_signature",
  "untrusted_signature",
  "chain_broken",
  "verification_failed",
  "dependency_unverified",
  "verification_unavailable",
] as const;
export type EvidenceGapKind = (typeof EVIDENCE_GAPS)[number];

export type FeatureTruth =
  | { kind: "undefined" }
  | {
      kind: "unproven";
      reason: string;
      missing_children?: string[];
      unverified_dependencies?: string[];
      cause?: EvidenceGapKind;
      next_step?: string;
    }
  | { kind: "verified"; commit: string; proof_hash: string }
  | { kind: "live"; commit: string; proof_hash: string; deploy_event: number }
  | { kind: "unverified_live_drift"; deploy_event: number; reason: string };

export const ITERATIONS = ["iterating", "stable", "pending"] as const;

export const PRIORITY_BANDS = ["P0", "P1", "P2"] as const;
export type PriorityBand = (typeof PRIORITY_BANDS)[number];

export const CHAIN_TIERS = ["main", "core", "support"] as const;
export type ChainTier = (typeof CHAIN_TIERS)[number];

export const PRIORITY_BAND_STYLE: Record<PriorityBand, string> = {
  P0: "bg-fail-tint text-destructive ring-destructive/30",
  P1: "bg-wait-tint text-warning ring-warning/30",
  P2: "bg-idle-tint text-muted-foreground ring-surface-border",
};

export const CHAIN_TIER_LABEL: Record<ChainTier, { zh: string; en: string; badge: string }> = {
  main: { zh: "主线", en: "Main", badge: "bg-fail-tint/70 text-destructive ring-destructive/25" },
  core: { zh: "核心", en: "Core", badge: "bg-wait-tint/70 text-warning ring-warning/25" },
  support: { zh: "外围", en: "Support", badge: "bg-idle-tint text-faint-foreground ring-surface-border" },
};

const readFeaturePriority = wOptObj({
  chain: wEnum(CHAIN_TIERS, "support"),
  band: wEnum(PRIORITY_BANDS, "P2"),
  priority_score: "n",
  fatality_score: "n",
  heat_score: "n",
  blast_score: "n",
  churn_commits: "n",
  fan_in: "n",
  friction_hits: "n",
  unproven_penalty: "n",
  cross_repo: "b",
});

const readChainRollup = wObj({
  chain: "s",
  tier: wEnum(CHAIN_TIERS, "support"),
  capabilities: "n",
  p0_count: "n",
  p1_count: "n",
  p2_count: "n",
  total_churn: "n",
  avg_priority: "n",
});
const readHotspot = wObj({ path: "s", commits: "n" });
const readPrioritySummary = wOptObj({
  window_days: "n",
  p0_count: "n",
  p1_count: "n",
  p2_count: "n",
  chains: wList(readChainRollup),
  top_hotspots: wList(readHotspot),
});

export const FEATURE_KINDS = [
  "domain",
  "capability",
  "initiative",
  "slice",
  "research-initiative",
  "subsystem",
] as const;
export type FeatureKind = (typeof FEATURE_KINDS)[number];

export const RELATION_KINDS = [
  "depends_on",
  "blocks",
  "implements",
  "extends",
  "relates_to",
  "supersedes",
  "verifies",
  "documented_by",
  "contains",
] as const;
export type RelationKind = (typeof RELATION_KINDS)[number];

export const BASELINE_TTL_STATES = [
  "fresh",
  "rollback_grace",
  "expired",
  "missing_timestamp",
] as const;
export type BaselineTtlState = (typeof BASELINE_TTL_STATES)[number];

export const BACKLOG_MODES = [
  "local",
  "local_fallback",
  "control_plane_registry",
  "error",
  "none",
] as const;
export type FeatureLocale = "zh" | "en";

export interface StateInfo {
  label: string;
  blurb: string;
  badge: string;
  dot: string;
}

export const STATE_INFO: Record<FeatureState, StateInfo> = {
  planned: {
    label: "Planned",
    blurb: "No landing: a task, a merge or an issue is not the capability",
    badge: "bg-idle-tint text-muted-foreground ring-surface-border",
    dot: "bg-muted-foreground",
  },
  implemented: {
    label: "Implemented",
    blurb: "Landed on the source, not verified in the running product",
    badge: "bg-info-tint text-info ring-info/25",
    dot: "bg-info",
  },
  verified: {
    label: "Verified",
    blurb: "A pass recorded after the newest landing; not deployed yet",
    badge: "bg-ok-tint text-success ring-success/25",
    dot: "bg-success",
  },
  live: {
    label: "Live",
    blurb: "A successful deploy finished after the newest landing",
    badge: "bg-ok-tint text-success ring-success/40",
    dot: "bg-success",
  },
};

export const TRUTH_INFO: Record<FeatureTruthKind, StateInfo> = {
  undefined: {
    label: "Undefined",
    blurb: "No verification specification declared in the feature registry",
    badge: "bg-idle-tint text-muted-foreground ring-surface-border",
    dot: "bg-idle-mark",
  },
  unproven: {
    label: "Unproven",
    blurb:
      "Verification spec exists, but lacks a cryptographically verified chain or proven dependencies",
    badge: "bg-wait-tint text-warning ring-warning/30",
    dot: "bg-wait-mark",
  },
  verified: {
    label: "Verified",
    blurb: "Candidate commit and all production dependencies pass cryptographic chain verification",
    badge: "bg-info-tint text-info ring-info/30",
    dot: "bg-info",
  },
  live: {
    label: "Live",
    blurb: "Cryptographically verified commit matches the live production deploy anchor",
    badge: "bg-ok-tint text-success ring-success/40",
    dot: "bg-ok-mark",
  },
  unverified_live_drift: {
    label: "Live without proof",
    blurb:
      "Live deployment claims this feature without a cryptographic verification proof; this is missing evidence, not a runtime failure",
    badge: "bg-wait-tint text-warning ring-warning/30",
    dot: "bg-wait-mark",
  },
};

const readSingleTruthCounts = wObj({
  undefined: "n",
  unproven: "n",
  verified: "n",
  live: "n",
  unverified_live_drift: "n",
});
export type SingleTruthCounts = ReturnType<typeof readSingleTruthCounts>;

const readSource = wObj({
  kind: wStr("link"),
  ref: "s",
  url: "s?",
  title: "s?",
  native: "b",
  linked: "b",
});
export type FeatureSource = ReturnType<typeof readSource>;

const readGate = wObj({ verdict: wStr("unknown"), reason: "s?", at_ms: "n?" });

const readGateGap = wOptObj({ event: "n?", missing: "s?", at_ms: "n?" });

const readTask = wObj({
  id: "n?",
  state: wStr("unknown"),
  kind: "s?",
  agent_id: "s?",
  session_id: "s?",
  objective: "n?",
  revisions: "n",
  candidate: "s?",
  base: "s?",
  landed_commit: "s?",
  updated_at_ms: "n?",
  gate_gap: readGateGap,
  review: wObj({ note: "s?", accepted: "b", sent_back: "b", last_gate: wOpt(readGate) }),
  gates: wList(readGate),
});
export type FeatureTask = ReturnType<typeof readTask>;

const readLanding = wObj({
  objective: "n?",
  task: "n?",
  kind: wStr("landed"),
  at_ms: "n?",
  event: "n?",
  commit: "s?",
  base: "s?",
  pr: "n?",
});
export type FeatureLanding = ReturnType<typeof readLanding>;

const readVerification = wObj({
  objective: "n?",
  result: wStr("none"),
  by: "s?",
  how: "s?",
  at_ms: "n?",
  event: "n?",
});
export type FeatureVerification = ReturnType<typeof readVerification>;

const readDeploy = wObj({
  event: "n?",
  at_ms: "n?",
  ok: "b",
  head: "s?",
  by: "s?",
  reason: "s?",
});
export type FeatureDeploy = ReturnType<typeof readDeploy>;
const normalizeDeploy = wOpt(readDeploy);

const readGap = wObj({ kind: wStr("gap"), objectives: "n[]", detail: "s?" });
export type FeatureGap = ReturnType<typeof readGap>;

const readOwner = wObj({
  task: "n?",
  agent_id: "s?",
  session_id: "s?",
  kind: "s?",
  state: wStr("unknown"),
  since_ms: "n?",
});
export type FeatureOwner = ReturnType<typeof readOwner>;
const normalizeOwner = wOpt(readOwner);

const readEvidenceDeploy = wOptObj({ event: "n?", head: "s?", at_ms: "n?" });

const readI18n = wOptObj({
  zh_cached: "n",
  zh_total: "n",
  zh_pending: "n",
  translator_configured: "b",
});

const readBlockerFields = wObj({
  kind: "s",
  reason: "s?",
  event: "n?",
  at_ms: "n?",
  task: "n?",
  agent_id: "s?",
  session_id: "s?",
  scenario: "s?",
  since_ms: "n?",
  red_ms: "n?",
  probed_ms: "n?",
  main: "s?",
  current_main: "s?",
  stale: "b",
  failure_count: "n",
  failures: "s[]",
});
export type FeatureBlocker = ReturnType<typeof readBlockerFields>;

function normalizeBlocker(v: unknown): FeatureBlocker | null {
  if (v == null) return null;
  const r = obj(v);
  if (!text(r.kind)) return null;
  const out = readBlockerFields(r);
  if (typeof r.failure_count !== "number" || !Number.isFinite(r.failure_count)) {
    out.failure_count = out.failures.length;
  }
  return out;
}

export interface FeatureRelation {
  kind: RelationKind;
  target: string;
  label: string | null;
}

export interface IntentClause {
  id: string;
  statement: string;
  examples: string[];
  counterexamples: string[];
}

export type IntentFilter = { kind: "all" } | { kind: "clause"; clause_id: string };
export interface IntentClauseSummary {
  total: number;
  verified: number;
  live: number;
}

export interface FeatureMissionGraph {
  relations_total: number;
  files_indexed: number;
  shared_files: Record<string, string[]>;
  hierarchy_roots: string[];
  single_truth_counts: SingleTruthCounts;
  single_truth_root_proof_hash: string | null;
}

export interface EvidenceBaseline {
  commit: string;
  signed: boolean;
  issued_at_ms?: number | null;
  expires_at_ms?: number | null;
  at_ms: number | null;
  ttl_state?: BaselineTtlState | null;
  rollback_grace_until_ms?: number | null;
  stale_reason?: string | null;
  rejected?: string | null;
}

export interface FeatureRuntimeEvidence {
  state: "unknown" | "red" | "healthy";
  source: string;
  target_kind?: "scenario" | "file" | "route" | null;
  target?: string | null;
  commit?: string | null;
  scenario?: string | null;
  main?: string | null;
  current_main?: string | null;
  at_ms?: number | null;
  probed_ms?: number | null;
  expires_at_ms?: number | null;
  detail?: string | null;
  stale?: boolean;
  failures?: string[];
  observed_features?: number;
  healthy_features?: number;
  red_features?: number;
  unobserved_features?: number;
}

const normalizeObjective = (v: unknown) => {
  const r = obj(v);
  return {
    id: optNum(r.id) ?? optNum(r.objective),
    title: optText(r.title),
    status: optText(r.status),
    adt_contract: normalizeAdtContract(r.adt_contract),
  };
};

const readEvidence = wObj({
  tasks_total: "n",
  tasks: wList(readTask),
  landings: wList(readLanding),
  verifications: wList(readVerification),
  deploy: normalizeDeploy,
  last_deploy: normalizeDeploy,
  newest_landing_at_ms: "n?",
});

function normalizeRelation(value: unknown): FeatureRelation | null {
  const r = obj(value);
  const kind = pickNull(r.kind, RELATION_KINDS);
  const target = optText(r.target);
  return kind && target !== null ? { kind, target, label: optText(r.label) } : null;
}

function normalizeIntentClause(value: unknown): IntentClause | null {
  const r = obj(value);
  const id = optText(r.id);
  const statement = optText(r.statement);
  return id !== null && statement !== null
    ? { id, statement, examples: strings(r.examples), counterexamples: strings(r.counterexamples) }
    : null;
}

export const emptySingleTruthCounts = (): SingleTruthCounts => ({
  undefined: 0,
  unproven: 0,
  verified: 0,
  live: 0,
  unverified_live_drift: 0,
});

export function countSingleTruth(
  features: ReadonlyArray<Pick<Feature, "single_truth">>,
): SingleTruthCounts {
  const out = emptySingleTruthCounts();
  for (const f of features) out[f.single_truth.kind] += 1;
  return out;
}

const normalizeSingleTruthCounts = (
  rawCounts: unknown,
  features: ReadonlyArray<Pick<Feature, "single_truth">>,
): SingleTruthCounts =>
  isRecord(rawCounts) ? readSingleTruthCounts(rawCounts) : countSingleTruth(features);

function normalizeMissionGraph(
  value: unknown,
  features: ReadonlyArray<Pick<Feature, "single_truth">> = [],
): FeatureMissionGraph {
  const r = obj(value);
  const shared_files: Record<string, string[]> = {};
  for (const [file, owners] of Object.entries(obj(r.shared_files))) {
    const ids = strings(owners);
    if (file && ids.length > 0) shared_files[file] = ids;
  }
  return {
    relations_total: num(r.relations_total),
    files_indexed: num(r.files_indexed),
    shared_files,
    hierarchy_roots: strings(r.hierarchy_roots),
    single_truth_counts: normalizeSingleTruthCounts(r.single_truth_counts, features),
    single_truth_root_proof_hash: optText(r.single_truth_root_proof_hash),
  };
}

function normalizeSingleTruth(rawTruth: unknown): FeatureTruth {
  if (!isRecord(rawTruth)) {
    return { kind: "unproven", reason: "missing or malformed single_truth payload" };
  }
  switch (rawTruth.kind) {
    case "undefined":
      return { kind: "undefined" };
    case "unproven": {
      const missing_children = strings(rawTruth.missing_children);
      const unverified_dependencies = strings(rawTruth.unverified_dependencies);
      const cause = pickNull(rawTruth.cause, EVIDENCE_GAPS) ?? undefined;
      const next_step = optText(rawTruth.next_step)?.trim() || undefined;
      return {
        kind: "unproven",
        reason: text(rawTruth.reason, "unproven"),
        ...(missing_children.length ? { missing_children } : {}),
        ...(unverified_dependencies.length ? { unverified_dependencies } : {}),
        ...(cause ? { cause } : {}),
        ...(next_step ? { next_step } : {}),
      };
    }
    case "verified": {
      const commit = optText(rawTruth.commit);
      const proof_hash = optText(rawTruth.proof_hash);
      return commit && proof_hash
        ? { kind: "verified", commit, proof_hash }
        : {
            kind: "unproven",
            reason: "malformed verified single_truth payload (missing commit or proof_hash)",
          };
    }
    case "live": {
      const commit = optText(rawTruth.commit);
      const proof_hash = optText(rawTruth.proof_hash);
      const deploy_event = optNum(rawTruth.deploy_event);
      return commit && proof_hash && deploy_event !== null
        ? { kind: "live", commit, proof_hash, deploy_event }
        : {
            kind: "unproven",
            reason:
              "malformed live single_truth payload (missing commit, proof_hash, or deploy_event)",
          };
    }
    case "unverified_live_drift": {
      const deploy_event = optNum(rawTruth.deploy_event);
      return deploy_event === null
        ? {
            kind: "unproven",
            reason: "malformed unverified_live_drift single_truth payload (missing deploy_event)",
          }
        : {
            kind: "unverified_live_drift",
            deploy_event,
            reason: text(rawTruth.reason, "live deployment lacks cryptographic verification proof"),
          };
    }
    default:
      return { kind: "unproven", reason: "unknown single_truth kind" };
  }
}

function normalizeEvidenceBaseline(v: unknown): EvidenceBaseline | null {
  if (!isRecord(v)) return null;
  const commit = optText(v.commit);
  if (!commit) return null;
  const ttl_state = pickNull(v.ttl_state, BASELINE_TTL_STATES);
  const out: EvidenceBaseline = {
    commit,
    signed: bool(v.signed),
    at_ms: optNum(v.at_ms),
    rejected: optText(v.rejected),
  };
  for (const k of ["issued_at_ms", "expires_at_ms", "rollback_grace_until_ms"] as const) {
    const n = optNum(v[k]);
    if (n !== null) out[k] = n;
  }
  if (ttl_state !== null) out.ttl_state = ttl_state;
  const stale = optText(v.stale_reason);
  if (stale !== null) out.stale_reason = stale;
  return out;
}

const RUNTIME_STATES = ["unknown", "red", "healthy"] as const;
const RUNTIME_TARGET_KINDS = ["scenario", "file", "route"] as const;

function normalizeRuntimeEvidence(v: unknown): FeatureRuntimeEvidence {
  if (!isRecord(v)) return { state: "unknown", source: "none" };
  const out: FeatureRuntimeEvidence = {
    state: pick(v.state, RUNTIME_STATES, "unknown"),
    source: text(v.source, "none"),
  };
  const tk = pickNull(v.target_kind, RUNTIME_TARGET_KINDS);
  if (tk !== null) out.target_kind = tk;
  for (const k of ["target", "commit", "scenario", "main", "current_main", "detail"] as const) {
    const s = optText(v[k]);
    if (s !== null) out[k] = s;
  }
  for (const k of [
    "at_ms",
    "probed_ms",
    "expires_at_ms",
    "observed_features",
    "healthy_features",
    "red_features",
    "unobserved_features",
  ] as const) {
    const n = optNum(v[k]);
    if (n !== null) out[k] = n;
  }
  if (v.stale === true) out.stale = true;
  const failures = strings(v.failures);
  if (failures.length > 0) out.failures = failures;
  return out;
}

function normalizeFeatureReleaseEvidence(v: unknown, truth: FeatureTruth) {
  const r = obj(v);
  const ver = obj(r.verification);
  return {
    deploy: readEvidenceDeploy(r.deploy),
    baseline: normalizeEvidenceBaseline(r.baseline),
    verification: {
      state: text(ver.state, truth.kind),
      commit: optText(ver.commit),
      proof_hash: optText(ver.proof_hash),
      source: text(ver.source, "none"),
    },
    runtime: normalizeRuntimeEvidence(r.runtime),
  };
}

const normalizeMissionReleaseEvidence = (v: unknown) => {
  const r = obj(v);
  const ver = obj(r.verification);
  return {
    deploy: readEvidenceDeploy(r.deploy),
    baseline: normalizeEvidenceBaseline(r.baseline),
    verification: {
      state: text(ver.state, "unproven"),
      counts: normalizeSingleTruthCounts(ver.counts, []),
      root_proof_hash: optText(ver.root_proof_hash),
      source: text(ver.source, "none"),
    },
    runtime: normalizeRuntimeEvidence(r.runtime),
  };
};

const readFeatureCore = wObj({
  id: "s",
  title: wStr("Untitled capability"),
  title_zh: "s?",
  summary: "s?",
  summary_zh: "s?",
  parent: "s?",
  kind: wEnum(FEATURE_KINDS, "capability"),
  tags: "s[]",
  files: "s[]",
  relations: wMapList(normalizeRelation),
  derives_from: "s[]",
  state: wEnum(STATES, "planned"),
  iteration: wEnum(ITERATIONS, "pending"),
  implemented: "b",
  verified: "b",
  live: "b",
  complete: "b",
  objectives: "n[]",
  objective_rows: wList(normalizeObjective),
  sources: wList(readSource),
  owner: normalizeOwner,
  last_owner: normalizeOwner,
  unowned: "b",
  blocked: normalizeBlocker,
  gaps: wList(readGap),
  evidence: readEvidence,
});

function normalizeFeature(v: unknown) {
  const r = obj(v);
  const single_truth = normalizeSingleTruth(r.single_truth);
  return {
    ...readFeatureCore(r),
    priority: readFeaturePriority(r.priority),
    release_evidence: normalizeFeatureReleaseEvidence(r.release_evidence, single_truth),
    single_truth,
  };
}
export type Feature = ReturnType<typeof normalizeFeature>;

const readMapping = wObj({
  kind: wEnum(["objectives", "file"] as const, "objectives"),
  path: "s?",
  error: "s?",
  live: "b",
  head: "s?",
});
export type FeatureMapping = Omit<ReturnType<typeof readMapping>, "live" | "head"> & {
  live?: boolean;
  head?: string | null;
};

const readMissionCore = wObj({
  id: "n",
  text: "s",
  text_zh: "s?",
  state: wStr("open"),
  halted: "s?",
  baseline: "s?",
  sources: "s[]!",
  gate: "s?",
  accept: wStr("review"),
  resident: wOpt(wObj({ name: "s?", session_id: "s?", state: "s?" })),
  gate_rejections: "n",
  gate_aborts: "n",
  backlog: "s?",
  backlog_mode: wOptEnum(BACKLOG_MODES),
  backlog_configured_path: "s?",
  backlog_error: "s?",
  source: wOpt(readSource),
  intent: wMapList(normalizeIntentClause),
  mapping: readMapping,
  blocker: normalizeBlocker,
  release_evidence: normalizeMissionReleaseEvidence,
  unmapped: wList(normalizeObjective),
});

const readMissionCounts = wObj({
  features: "n",
  planned: "n",
  implemented: "n",
  verified: "n",
  live: "n",
  blocked: "n",
  unowned: "n",
  complete: "n",
});

function normalizeMission(v: unknown) {
  const r = obj(v);
  const features = list(r.features).map(normalizeFeature);
  const counts = readMissionCounts(r.counts);
  const rawCounts = obj(r.counts);
  if (typeof rawCounts.features !== "number" || !Number.isFinite(rawCounts.features)) {
    counts.features = features.length;
  }
  return {
    ...readMissionCore(r),
    truth_supported: r.truth_supported == null ? true : bool(r.truth_supported),
    counts,
    graph: normalizeMissionGraph(r.graph, features),
    priority_summary: readPrioritySummary(r.priority_summary),
    features,
  };
}
export type FeatureMission = ReturnType<typeof normalizeMission>;

const normalizeCairnKernel = wObj({
  kernel: "s", proof: "s", verified_ok: "b", reason: "s?",
  sources_ok: "i+", sources_total: "i+", artifacts_ok: "i+", artifacts_total: "i+",
  verified_cases: "i+?", canonical_ir_sha256: "s?", release_llvm_ir_sha256: "s?",
  rust_sha256: "s?", go_sha256: "s?",
});

export const normalizeCairnProof = wOptObj({
  verified_ok: "b", units: "i+", ops_count: "i+", ir_sha256: "s?", unit_names: "s[]",
  verified_cases: "i+?", sources_verified: "i+?", kernels_ok: "i+?", kernels_total: "i+?",
  reason: "s?", kernels: wList(normalizeCairnKernel),
});
export type CairnProof = NonNullable<ReturnType<typeof normalizeCairnProof>>;

export const normalizeFeatureMap = wObj({
  generated_at_ms: "n",
  deploy: normalizeDeploy,
  live_anchor: normalizeDeploy,
  server_build_head: "s?",
  cairn_proof: normalizeCairnProof,
  missions: wList(normalizeMission),
  i18n: readI18n,
});
export type FeatureMap = ReturnType<typeof normalizeFeatureMap>;

export const fetchFeatureMap = (signal: AbortSignal): Promise<FeatureMap> =>
  readApi("/api/features", signal, normalizeFeatureMap);
export const peekFeatureMap = (): FeatureMap | null => peekApi("/api/features", normalizeFeatureMap);

export type MissionFeatureModel =
  | {
      kind: "code-registry";
      missionId: number;
      truthSupported: true;
      mappingKind: FeatureMapping["kind"];
    }
  | { kind: "non-code"; missionId: number; truthSupported: false; mappingKind: "objectives" };

export function missionFeatureModel(
  mission: Pick<FeatureMission, "id" | "truth_supported" | "mapping"> | null,
): MissionFeatureModel | null {
  if (!mission) return null;
  return mission.truth_supported === false
    ? { kind: "non-code", missionId: mission.id, truthSupported: false, mappingKind: "objectives" }
    : {
        kind: "code-registry",
        missionId: mission.id,
        truthSupported: true,
        mappingKind: mission.mapping.kind,
      };
}

export const missionTruthSupported = (
  mission: Pick<FeatureMission, "truth_supported"> | null,
): boolean => mission?.truth_supported !== false;

export const featureTitle = (
  f: Pick<Feature, "title" | "title_zh">,
  locale: FeatureLocale,
): string => (locale === "zh" && f.title_zh ? f.title_zh : f.title);

export const featureSummary = (
  f: Pick<Feature, "summary" | "summary_zh">,
  locale: FeatureLocale,
): string | null => (locale === "zh" && f.summary_zh ? f.summary_zh : f.summary);

export const missionText = (
  m: Pick<FeatureMission, "text" | "text_zh">,
  locale: FeatureLocale,
): string => (locale === "zh" && m.text_zh ? m.text_zh : m.text);

const STATE_ZH: Record<FeatureState, [string, string]> = {
  planned: ["规划中", "尚未落地代码：仅新建任务、PR 或 Issue 不算已实现"],
  implemented: ["已实现", "代码已合入主干源码，但尚未在运行产物中完成验证"],
  verified: ["已验证", "最近一次落地后已有验证通过记录，但尚未部署上线"],
  live: ["已上线", "最近一次落地之后已有成功部署记录"],
};

export const stateLabel = (s: FeatureState, locale: FeatureLocale): string =>
  locale === "zh" ? STATE_ZH[s][0] : STATE_INFO[s].label;
export const stateBlurb = (s: FeatureState, locale: FeatureLocale): string =>
  locale === "zh" ? STATE_ZH[s][1] : STATE_INFO[s].blurb;

const RELATION_LABELS: Record<RelationKind, { zh: [string, string]; en: [string, string] }> = {
  depends_on: { zh: ["依赖", "被依赖"], en: ["depends on", "required by"] },
  blocks: { zh: ["阻塞", "被阻塞"], en: ["blocks", "blocked by"] },
  implements: { zh: ["实现", "由…实现"], en: ["implements", "implemented by"] },
  extends: { zh: ["扩展", "被扩展"], en: ["extends", "extended by"] },
  relates_to: { zh: ["关联", "关联"], en: ["relates to", "related to"] },
  supersedes: { zh: ["替代", "被替代"], en: ["supersedes", "superseded by"] },
  verifies: { zh: ["验证", "被验证"], en: ["verifies", "verified by"] },
  documented_by: { zh: ["文档化", "归档说明"], en: ["documented by", "documents"] },
  contains: { zh: ["包含", "隶属于"], en: ["contains", "contained by"] },
};
export const relationLabel = (kind: RelationKind, locale: FeatureLocale, inverse = false): string =>
  RELATION_LABELS[kind][locale][inverse ? 1 : 0];

const FEATURE_KIND_ZH: Record<FeatureKind, string> = {
  domain: "领域",
  capability: "能力",
  initiative: "计划",
  slice: "切片",
  "research-initiative": "研究计划",
  subsystem: "子系统",
};
export const featureKindLabel = (kind: FeatureKind, locale: FeatureLocale): string =>
  locale === "zh" ? FEATURE_KIND_ZH[kind] : kind;

const TRUTH_ZH: Record<FeatureTruthKind, [string, string]> = {
  undefined: ["未定义", "能力注册表中尚未声明原子验证规约"],
  unproven: ["待证明", "已声明验证规约，但尚无密码学验链证明或依赖未闭环"],
  verified: ["已验证", "候选提交及全部生产依赖均已通过密码学链式验证"],
  live: ["已上线", "密码学已验提交与当前生产部署锚点一致"],
  unverified_live_drift: [
    "线上缺证",
    "线上运行态声称包含该能力，但缺少密码学验证证明（缺证，不是运行故障）",
  ],
};
export const featureTruthLabel = (kind: FeatureTruthKind, locale: FeatureLocale): string =>
  locale === "zh" ? TRUTH_ZH[kind][0] : TRUTH_INFO[kind].label;
export const featureTruthBlurb = (kind: FeatureTruthKind, locale: FeatureLocale): string =>
  locale === "zh" ? TRUTH_ZH[kind][1] : TRUTH_INFO[kind].blurb;

export function featureTruthDetail(truth: FeatureTruth, locale: FeatureLocale): string {
  const zh = locale === "zh";
  switch (truth.kind) {
    case "undefined":
      return zh ? "未声明验证规约" : "No verification spec";
    case "unproven":
      return truth.reason;
    case "verified":
      return zh
        ? `提交 ${truth.commit.slice(0, 8)} · 证明 ${truth.proof_hash.slice(0, 15)}…`
        : `commit ${truth.commit.slice(0, 8)} · proof ${truth.proof_hash.slice(0, 15)}…`;
    case "live":
      return zh
        ? `提交 ${truth.commit.slice(0, 8)} · 部署 #${truth.deploy_event} · 证明 ${truth.proof_hash.slice(0, 15)}…`
        : `commit ${truth.commit.slice(0, 8)} · deploy #${truth.deploy_event} · proof ${truth.proof_hash.slice(0, 15)}…`;
    case "unverified_live_drift":
      return zh
        ? `未验线上漂移${truth.deploy_event > 0 ? `（部署 #${truth.deploy_event}）` : ""}：${truth.reason}`
        : `unverified live drift${truth.deploy_event > 0 ? ` (deploy #${truth.deploy_event})` : ""}: ${truth.reason}`;
  }
}

export const groupByTruth = (features: Feature[]) =>
  FEATURE_TRUTH_KINDS.map((kind) => ({
    kind,
    info: TRUTH_INFO[kind],
    features: features.filter((f) => f.single_truth.kind === kind),
  }));

export const featuresForIntent = (features: Feature[], filter: IntentFilter): Feature[] =>
  filter.kind === "all"
    ? features
    : features.filter((f) => f.derives_from.includes(filter.clause_id));

export function intentClauseSummary(features: Feature[], clauseId: string): IntentClauseSummary {
  const derived = featuresForIntent(features, { kind: "clause", clause_id: clauseId });
  return {
    total: derived.length,
    verified: derived.filter((f) => f.single_truth.kind === "verified").length,
    live: derived.filter((f) => f.single_truth.kind === "live").length,
  };
}

export const objectiveName = (mission: number, objective: number | null): string =>
  objective === null ? "objective ?" : `${mission}/${String(objective).padStart(3, "0")}`;

const GAP_MSG: Record<string, [zh: (n: string) => string, en: (n: string) => string]> = {
  objective_missing: [
    (n) => `映射引用了 ${n}，但 backlog 中不存在`,
    (n) => `mapping names ${n}, not in the backlog`,
  ],
  not_landed: [(n) => `尚未落地：${n}`, (n) => `not landed: ${n}`],
  unverified: [(n) => `已落地未验证：${n}`, (n) => `landed, not verified: ${n}`],
  verification_failed: [(n) => `验证失败：${n}`, (n) => `verification failed: ${n}`],
  not_deployed: [
    (n) => `在最近一次成功部署之后才落地：${n}`,
    (n) => `landed after the newest successful deploy: ${n}`,
  ],
  no_deploy_record: [() => "没有部署记录：是否上线未知", () => "no deploy record: live is unknown"],
  live_not_observable: [
    () => "没有部署流水线发布此源码：无法观测是否上线",
    () => "no deploy ships this source: live is not observable",
  ],
  no_task: [() => "从未分配过任务", () => "no task has ever been assigned"],
  no_objective: [() => "未关联任何目标", () => "names no objective"],
  accepted_without_landing: [
    () => "绕过门禁被接受：永远不会落地",
    () => "accepted outside a gate: it never lands",
  ],
};

export function gapText(gap: FeatureGap, mission: number, locale: FeatureLocale = "en"): string {
  const named = gap.objectives.map((o) => objectiveName(mission, o)).join(", ");
  if (
    gap.objectives.length === 0 &&
    gap.detail !== null &&
    (gap.kind === "unverified" || gap.kind === "not_deployed")
  ) {
    return gap.detail;
  }
  const tpl = GAP_MSG[gap.kind];
  return tpl ? tpl[locale === "zh" ? 0 : 1](named) : (gap.detail ?? gap.kind);
}

export function landingLabel(
  landing: FeatureLanding,
  when: string,
  locale: FeatureLocale = "en",
): string {
  const commit = landing.commit ? ` · ${landing.commit.slice(0, 10)}` : "";
  const at = when ? ` · ${when}` : "";
  const zh = locale === "zh";
  if (landing.kind === "main_commit") {
    const pr = landing.pr === null ? "" : ` (PR #${landing.pr})`;
    return `${zh ? "已合并进主干" : "merged on main"}${pr}${commit}${at}`;
  }
  if (landing.kind === "owner_landing") {
    return `${zh ? "门禁内负责人落地" : "gated owner landing"}${commit}${at}`;
  }
  const task =
    landing.task === null ? (zh ? "某任务" : "a task") : `${zh ? "任务" : "task"} #${landing.task}`;
  const verb =
    landing.kind === "solved_on_base"
      ? zh
        ? "已在基线上解决"
        : "solved on the base"
      : zh
        ? "已落地"
        : "landed";
  return `${verb} ${task}${commit}${at}`;
}

export function sourceLabel(source: FeatureSource): string {
  const ref = source.ref;
  const bare = ref.startsWith(`${source.kind}:`) ? ref.slice(source.kind.length + 1) : ref;
  const hash = /^\d+$/.test(bare) ? "#" : "";
  const map: Record<string, string> = {
    objective: `Objective ${bare}`,
    verification: `Verification ${bare}`,
    mission: `Mission ${bare}`,
    task: `Task #${bare}`,
    deploy: `Deploy #${bare}`,
    issue: `Issue ${hash}${bare}`,
    pr: `PR ${hash}${bare}`,
    request: "Owner request",
  };
  return Object.hasOwn(map, source.kind) ? map[source.kind] : `${source.kind} ${bare}`;
}

export const isExternal = (source: FeatureSource): boolean => !source.native && source.url !== null;

/** Only absolute http(s) URLs with a host and no whitespace/control bytes may render as external links. */
export function isSafeHttpUrl(raw: string | null | undefined): raw is string {
  if (typeof raw !== "string" || !/^https?:\/\//i.test(raw) || /[\u0000- \u007f]/.test(raw)) return false;
  try { const url = new URL(raw); return (url.protocol === "http:" || url.protocol === "https:") && url.hostname !== ""; } catch { return false; }
}

export function newestVerification(feature: Feature): FeatureVerification | null {
  let newest: FeatureVerification | null = null;
  for (const v of feature.evidence.verifications) {
    if (v.result !== "none" && (newest === null || (v.at_ms ?? 0) > (newest.at_ms ?? 0))) {
      newest = v;
    }
  }
  return newest;
}

export function verificationNote(feature: Feature, locale: FeatureLocale = "en"): string {
  const newest = newestVerification(feature);
  const zh = locale === "zh";
  const by = newest?.by ?? (zh ? "某人" : "someone");
  if (newest === null) {
    return feature.live
      ? zh
        ? "从未验证"
        : "never verified"
      : zh
        ? "暂无验证记录"
        : "no verification recorded";
  }
  if (newest.result !== "pass") {
    return zh ? `${by} 的验证结果：${newest.result}` : `verification ${newest.result} by ${by}`;
  }
  if (!feature.implemented) {
    return zh
      ? `最近一次通过由 ${by} 给出；另有目标尚未落地`
      : `latest pass by ${by}; another objective has not landed`;
  }
  if (!feature.verified) {
    return zh
      ? `最近一次通过由 ${by} 给出；另有已落地目标未验证`
      : `latest pass by ${by}; another landed objective is not verified`;
  }
  return zh ? `已由 ${by} 验证` : `verified by ${by}`;
}

export function deployNote(feature: Feature, locale: FeatureLocale = "en"): string {
  const deploy = feature.evidence.deploy;
  const zh = locale === "zh";
  if (deploy !== null) {
    const head = deploy.head ? deploy.head.slice(0, 12) : zh ? "未知版本" : "unknown";
    if (deploy.ok) return zh ? `已部署 ${head}` : `deployed ${head}`;
    return zh
      ? `部署 ${head} 失败${deploy.reason ? `：${deploy.reason}` : ""}`
      : `deploy ${head} failed${deploy.reason ? `: ${deploy.reason}` : ""}`;
  }
  if (!feature.implemented) return zh ? "未部署：尚无任何落地" : "not deployed: nothing has landed";
  const kinds = new Set(feature.gaps.map((g) => g.kind));
  if (kinds.has("live_not_observable")) {
    return zh
      ? "没有部署流水线发布此源码：无法观测是否上线"
      : "no deploy ships this source: live is not observable";
  }
  if (kinds.has("not_deployed")) {
    return zh
      ? "未部署：在最近一次成功部署之后才落地"
      : "not deployed: landed after the newest successful deploy";
  }
  if (kinds.has("no_deploy_record")) return zh ? "没有部署记录" : "no deploy record";
  return zh ? "尚未部署" : "not deployed yet";
}

export function backlogExplanation(mission: FeatureMission, locale: FeatureLocale = "en"): string {
  const zh = locale === "zh";
  const backlog = mission.backlog ?? (zh ? "目标清单路径" : "path");
  const hasMapped = mission.mapping.kind === "file" && mission.features.length > 0;
  return zh
    ? `任务 backlog（${backlog}）无法读取：各目标进度未知，${hasMapped ? "下方能力列表仍由映射文件提供" : "因此地图暂无可展示的能力项"}`
    : `The mission's backlog ${backlog} could not be read: its objectives are unknown, ${hasMapped ? "the capabilities below come from its mapping" : "so the map has no capabilities to show"}`;
}

export function blockerText(blocker: FeatureBlocker, locale: FeatureLocale = "en"): string {
  const shortMain = blocker.main ? blocker.main.slice(0, 8) : null;
  const shortCur = blocker.current_main ? blocker.current_main.slice(0, 8) : null;
  const zh = locale === "zh";
  const reasonSuffix = blocker.reason ? `${zh ? "：" : ": "}${blocker.reason}` : "";
  switch (blocker.kind) {
    case "mission_halted":
      return `${zh ? "任务已中止" : "mission halted"}${reasonSuffix}`;
    case "mission_paused":
      return `${zh ? "任务已暂停" : "mission paused"}${reasonSuffix}`;
    case "main_red": {
      if (zh) {
        const chk = blocker.scenario ? ` ${blocker.scenario} ` : "";
        if (blocker.stale) {
          if (shortMain && shortCur) {
            return `旧基线 ${shortMain} 的${chk}检查曾失败（当前已推进至 ${shortCur}，等待复测）`;
          }
          return `${shortMain ? `旧基线 ${shortMain} ` : "历史基线"}的${chk}检查曾失败（等待复测）`;
        }
        const cnt = blocker.failure_count > 0 ? `（${blocker.failure_count} 项失败）` : "";
        return `主干${shortMain ? ` ${shortMain} ` : ""}检查${chk}失败${cnt}`;
      }
      if (blocker.stale) {
        const scen = blocker.scenario ? ` on ${blocker.scenario}` : "";
        const at = shortMain ? ` at ${shortMain}` : "";
        const now = shortCur ? ` (now at ${shortCur}, awaiting re-check)` : " (awaiting re-check)";
        return `main was red${scen}${at}${now}`;
      }
      return `main is red${blocker.scenario ? ` on ${blocker.scenario}` : ""}${shortMain ? ` (${shortMain})` : ""}${blocker.failure_count > 0 ? ` · ${blocker.failure_count} failed` : ""}`;
    }
    case "sent_back":
      return `${zh ? "任务" : "task"} #${blocker.task ?? "?"} ${zh ? "已退回修改" : "sent back"}${reasonSuffix}`;
    case "cancelled":
      return `${zh ? "任务" : "task"} #${blocker.task ?? "?"} ${zh ? "已取消" : "cancelled"}${reasonSuffix}`;
    case "accepted_without_landing":
      return zh ? "已在门禁外验收：未合并到主干" : "accepted outside a gate: it never lands";
    default:
      return blocker.kind;
  }
}

export const ownerText = (owner: FeatureOwner | null): string | null =>
  owner === null
    ? null
    : `${owner.agent_id ?? owner.session_id ?? "unknown agent"} · task #${owner.task ?? "?"} (${owner.state})`;
