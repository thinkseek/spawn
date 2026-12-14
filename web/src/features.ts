import {
  isRecord,
  readObject as obj,
  readList as list,
  readText as text,
  readOptionalText as optText,
  readNumber as num,
  readOptionalNumber as optNum,
  readBool as bool,
  readStrings as strings,
  readNumbers as numbers,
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

export interface SingleTruthCounts {
  undefined: number;
  unproven: number;
  verified: number;
  live: number;
  unverified_live_drift: number;
}

export const ITERATIONS = ["iterating", "stable", "pending"] as const;
export type FeatureIteration = (typeof ITERATIONS)[number];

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

export interface FeatureSource {
  kind: string;
  ref: string;
  url: string | null;
  title: string | null;
  native: boolean;
  linked: boolean;
}

export interface FeatureGate {
  verdict: string;
  reason: string | null;
  at_ms: number | null;
}

export interface FeatureTask {
  id: number | null;
  state: string;
  kind: string | null;
  agent_id: string | null;
  session_id: string | null;
  objective: number | null;
  revisions: number;
  candidate: string | null;
  base: string | null;
  updated_at_ms: number | null;
  review: {
    note: string | null;
    accepted: boolean;
    sent_back: boolean;
    last_gate: FeatureGate | null;
  };
  gates: FeatureGate[];
}

export interface FeatureLanding {
  objective: number | null;
  task: number | null;
  kind: string;
  at_ms: number | null;
  event: number | null;
  commit: string | null;
  base: string | null;
  pr: number | null;
}

export interface FeatureVerification {
  objective: number | null;
  result: string;
  by: string | null;
  how: string | null;
  at_ms: number | null;
  event: number | null;
}

export interface FeatureDeploy {
  event: number | null;
  at_ms: number | null;
  ok: boolean;
  head: string | null;
  by: string | null;
  reason: string | null;
}

export interface FeatureGap {
  kind: string;
  objectives: number[];
  detail: string | null;
}

export interface FeatureBlocker {
  kind: string;
  reason: string | null;
  event: number | null;
  at_ms: number | null;
  task: number | null;
  agent_id: string | null;
  session_id: string | null;
  scenario: string | null;
  since_ms: number | null;
  red_ms: number | null;
  probed_ms: number | null;
  main: string | null;
  current_main: string | null;
  stale: boolean;
  failure_count: number;
  failures: string[];
}

export interface FeatureOwner {
  task: number | null;
  agent_id: string | null;
  session_id: string | null;
  kind: string | null;
  state: string;
  since_ms: number | null;
}

export interface FeatureEvidence {
  tasks_total: number;
  tasks: FeatureTask[];
  landings: FeatureLanding[];
  verifications: FeatureVerification[];
  deploy: FeatureDeploy | null;
  last_deploy: FeatureDeploy | null;
  newest_landing_at_ms: number | null;
}

export interface EvidenceDeploy {
  event: number | null;
  head: string | null;
  at_ms: number | null;
}

export const BASELINE_TTL_STATES = [
  "fresh",
  "rollback_grace",
  "expired",
  "missing_timestamp",
] as const;
export type BaselineTtlState = (typeof BASELINE_TTL_STATES)[number];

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

export interface FeatureVerificationEvidence {
  state: string;
  commit: string | null;
  proof_hash: string | null;
  source: string;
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

export interface FeatureReleaseEvidence {
  deploy: EvidenceDeploy | null;
  baseline: EvidenceBaseline | null;
  verification: FeatureVerificationEvidence;
  runtime: FeatureRuntimeEvidence;
}

export interface MissionReleaseEvidence {
  deploy: EvidenceDeploy | null;
  baseline: EvidenceBaseline | null;
  verification: {
    state: string;
    counts: SingleTruthCounts;
    root_proof_hash: string | null;
    source: string;
  };
  runtime: FeatureRuntimeEvidence;
}

export interface ObjectiveAdtContract {
  summary: string;
  types: string[];
  invariants: string[];
}

export function normalizeAdtContract(value: unknown): ObjectiveAdtContract | null {
  if (!isRecord(value)) return null;
  const summary = optText(value.summary)?.trim();
  if (!summary) return null;
  const entries = (items: unknown) =>
    strings(items)
      .map((s) => s.trim())
      .filter(Boolean);
  return { summary, types: entries(value.types), invariants: entries(value.invariants) };
}

export interface FeatureObjective {
  id: number | null;
  title: string | null;
  status: string | null;
  adt_contract: ObjectiveAdtContract | null;
}

export const BACKLOG_MODES = [
  "local",
  "local_fallback",
  "control_plane_registry",
  "error",
  "none",
] as const;
export type BacklogMode = (typeof BACKLOG_MODES)[number];
export type FeatureLocale = "zh" | "en";

export interface FeatureMapI18n {
  zh_cached: number;
  zh_total: number;
  zh_pending: number;
  translator_configured: boolean;
}

export interface Feature {
  id: string;
  title: string;
  title_zh: string | null;
  summary: string | null;
  summary_zh: string | null;
  parent: string | null;
  kind: FeatureKind;
  tags: string[];
  files: string[];
  relations: FeatureRelation[];
  derives_from: string[];
  state: FeatureState;
  iteration: FeatureIteration;
  implemented: boolean;
  verified: boolean;
  live: boolean;
  complete: boolean;
  objectives: number[];
  objective_rows: FeatureObjective[];
  sources: FeatureSource[];
  owner: FeatureOwner | null;
  last_owner: FeatureOwner | null;
  unowned: boolean;
  blocked: FeatureBlocker | null;
  gaps: FeatureGap[];
  evidence: FeatureEvidence;
  release_evidence: FeatureReleaseEvidence;
  single_truth: FeatureTruth;
}

export interface FeatureMapping {
  kind: "objectives" | "file";
  path: string | null;
  error: string | null;
  live?: boolean;
  head?: string | null;
}

export interface FeatureMission {
  id: number;
  text: string;
  text_zh: string | null;
  state: string;
  halted: string | null;
  baseline: string | null;
  sources: string[];
  gate: string | null;
  accept: string;
  resident: { name: string | null; session_id: string | null; state: string | null } | null;
  gate_rejections: number;
  gate_aborts: number;
  backlog: string | null;
  backlog_mode: BacklogMode | null;
  backlog_configured_path: string | null;
  backlog_error: string | null;
  source: FeatureSource | null;
  mapping: FeatureMapping;
  intent: IntentClause[];
  truth_supported: boolean;
  blocker: FeatureBlocker | null;
  release_evidence: MissionReleaseEvidence;
  counts: {
    features: number;
    planned: number;
    implemented: number;
    verified: number;
    live: number;
    blocked: number;
    unowned: number;
    complete: number;
  };
  graph: FeatureMissionGraph;
  features: Feature[];
  unmapped: FeatureObjective[];
}

export interface FeatureMap {
  generated_at_ms: number;
  deploy: FeatureDeploy | null;
  live_anchor: FeatureDeploy | null;
  server_build_head: string | null;
  missions: FeatureMission[];
  i18n: FeatureMapI18n | null;
}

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

export function missionTruthSupported(
  mission: Pick<FeatureMission, "truth_supported"> | null,
): boolean {
  return mission?.truth_supported !== false;
}

const pick = <T extends string>(allowed: readonly T[], v: unknown, fallback: T): T =>
  allowed.includes(v as T) ? (v as T) : fallback;

const pickNull = <T extends string>(allowed: readonly T[], v: unknown): T | null =>
  allowed.includes(v as T) ? (v as T) : null;

function normalizeRelation(value: unknown): FeatureRelation | null {
  const r = obj(value);
  const kind = pickNull(RELATION_KINDS, r.kind);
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

export function emptySingleTruthCounts(): SingleTruthCounts {
  return { undefined: 0, unproven: 0, verified: 0, live: 0, unverified_live_drift: 0 };
}

export function countSingleTruth(
  features: ReadonlyArray<Pick<Feature, "single_truth">>,
): SingleTruthCounts {
  const out = emptySingleTruthCounts();
  for (const f of features) out[f.single_truth.kind] += 1;
  return out;
}

function normalizeSingleTruthCounts(
  rawCounts: unknown,
  features: ReadonlyArray<Pick<Feature, "single_truth">>,
): SingleTruthCounts {
  if (!isRecord(rawCounts)) return countSingleTruth(features);
  const r = obj(rawCounts);
  return {
    undefined: num(r.undefined),
    unproven: num(r.unproven),
    verified: num(r.verified),
    live: num(r.live),
    unverified_live_drift: num(r.unverified_live_drift),
  };
}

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

const normalizeGate = (v: unknown): FeatureGate => {
  const r = obj(v);
  return { verdict: text(r.verdict, "unknown"), reason: optText(r.reason), at_ms: optNum(r.at_ms) };
};

const normalizeSource = (v: unknown): FeatureSource => {
  const r = obj(v);
  return {
    kind: text(r.kind, "link"),
    ref: text(r.ref),
    url: optText(r.url),
    title: optText(r.title),
    native: bool(r.native),
    linked: bool(r.linked),
  };
};

const normalizeTask = (v: unknown): FeatureTask => {
  const r = obj(v);
  const rev = obj(r.review);
  return {
    id: optNum(r.id),
    state: text(r.state, "unknown"),
    kind: optText(r.kind),
    agent_id: optText(r.agent_id),
    session_id: optText(r.session_id),
    objective: optNum(r.objective),
    revisions: num(r.revisions),
    candidate: optText(r.candidate),
    base: optText(r.base),
    updated_at_ms: optNum(r.updated_at_ms),
    review: {
      note: optText(rev.note),
      accepted: bool(rev.accepted),
      sent_back: bool(rev.sent_back),
      last_gate: rev.last_gate == null ? null : normalizeGate(rev.last_gate),
    },
    gates: list(r.gates).map(normalizeGate),
  };
};

const normalizeLanding = (v: unknown): FeatureLanding => {
  const r = obj(v);
  return {
    objective: optNum(r.objective),
    task: optNum(r.task),
    kind: text(r.kind, "landed"),
    at_ms: optNum(r.at_ms),
    event: optNum(r.event),
    commit: optText(r.commit),
    base: optText(r.base),
    pr: optNum(r.pr),
  };
};

const normalizeVerification = (v: unknown): FeatureVerification => {
  const r = obj(v);
  return {
    objective: optNum(r.objective),
    result: text(r.result, "none"),
    by: optText(r.by),
    how: optText(r.how),
    at_ms: optNum(r.at_ms),
    event: optNum(r.event),
  };
};

const normalizeDeploy = (v: unknown): FeatureDeploy | null => {
  if (v == null) return null;
  const r = obj(v);
  return {
    event: optNum(r.event),
    at_ms: optNum(r.at_ms),
    ok: bool(r.ok),
    head: optText(r.head),
    by: optText(r.by),
    reason: optText(r.reason),
  };
};

const normalizeGap = (v: unknown): FeatureGap => {
  const r = obj(v);
  return {
    kind: text(r.kind, "gap"),
    objectives: numbers(r.objectives),
    detail: optText(r.detail),
  };
};

const normalizeBlocker = (v: unknown): FeatureBlocker | null => {
  if (v == null) return null;
  const r = obj(v);
  const kind = text(r.kind);
  if (!kind) return null;
  const failures = strings(r.failures);
  return {
    kind,
    reason: optText(r.reason),
    event: optNum(r.event),
    at_ms: optNum(r.at_ms),
    task: optNum(r.task),
    agent_id: optText(r.agent_id),
    session_id: optText(r.session_id),
    scenario: optText(r.scenario),
    since_ms: optNum(r.since_ms),
    red_ms: optNum(r.red_ms),
    probed_ms: optNum(r.probed_ms),
    main: optText(r.main),
    current_main: optText(r.current_main),
    stale: bool(r.stale),
    failure_count: num(r.failure_count, failures.length),
    failures,
  };
};

const normalizeOwner = (v: unknown): FeatureOwner | null => {
  if (v == null) return null;
  const r = obj(v);
  return {
    task: optNum(r.task),
    agent_id: optText(r.agent_id),
    session_id: optText(r.session_id),
    kind: optText(r.kind),
    state: text(r.state, "unknown"),
    since_ms: optNum(r.since_ms),
  };
};

const normalizeObjective = (v: unknown): FeatureObjective => {
  const r = obj(v);
  return {
    id: optNum(r.id) ?? optNum(r.objective),
    title: optText(r.title),
    status: optText(r.status),
    adt_contract: normalizeAdtContract(r.adt_contract),
  };
};

function normalizeSingleTruth(rawTruth: unknown): FeatureTruth {
  if (!isRecord(rawTruth))
    return { kind: "unproven", reason: "missing or malformed single_truth payload" };
  switch (rawTruth.kind) {
    case "undefined":
      return { kind: "undefined" };
    case "unproven": {
      const missing_children = strings(rawTruth.missing_children);
      const unverified_dependencies = strings(rawTruth.unverified_dependencies);
      const cause = pickNull(EVIDENCE_GAPS, rawTruth.cause) ?? undefined;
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

const normalizeEvidenceDeploy = (v: unknown): EvidenceDeploy | null =>
  isRecord(v) ? { event: optNum(v.event), head: optText(v.head), at_ms: optNum(v.at_ms) } : null;

function normalizeEvidenceBaseline(v: unknown): EvidenceBaseline | null {
  if (!isRecord(v)) return null;
  const commit = optText(v.commit);
  if (!commit) return null;
  const ttl_state = pickNull(BASELINE_TTL_STATES, v.ttl_state);
  const out: EvidenceBaseline = {
    commit,
    signed: bool(v.signed),
    at_ms: optNum(v.at_ms),
    rejected: optText(v.rejected),
  };
  const issued = optNum(v.issued_at_ms);
  const expires = optNum(v.expires_at_ms);
  const grace = optNum(v.rollback_grace_until_ms);
  const stale = optText(v.stale_reason);
  if (issued !== null) out.issued_at_ms = issued;
  if (expires !== null) out.expires_at_ms = expires;
  if (ttl_state !== null) out.ttl_state = ttl_state;
  if (grace !== null) out.rollback_grace_until_ms = grace;
  if (stale !== null) out.stale_reason = stale;
  return out;
}

const RUNTIME_STATES = ["unknown", "red", "healthy"] as const;
const RUNTIME_TARGET_KINDS = ["scenario", "file", "route"] as const;

function normalizeRuntimeEvidence(v: unknown): FeatureRuntimeEvidence {
  if (!isRecord(v)) return { state: "unknown", source: "none" };
  const out: FeatureRuntimeEvidence = {
    state: pick(RUNTIME_STATES, v.state, "unknown"),
    source: text(v.source, "none"),
  };
  const tk = pickNull(RUNTIME_TARGET_KINDS, v.target_kind);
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

function normalizeFeatureReleaseEvidence(v: unknown, truth: FeatureTruth): FeatureReleaseEvidence {
  const r = obj(v);
  const ver = obj(r.verification);
  return {
    deploy: normalizeEvidenceDeploy(r.deploy),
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

function normalizeMissionReleaseEvidence(v: unknown): MissionReleaseEvidence {
  const r = obj(v);
  const ver = obj(r.verification);
  return {
    deploy: normalizeEvidenceDeploy(r.deploy),
    baseline: normalizeEvidenceBaseline(r.baseline),
    verification: {
      state: text(ver.state, "unproven"),
      counts: normalizeSingleTruthCounts(ver.counts, []),
      root_proof_hash: optText(ver.root_proof_hash),
      source: text(ver.source, "none"),
    },
    runtime: normalizeRuntimeEvidence(r.runtime),
  };
}

function normalizeFeature(v: unknown): Feature {
  const r = obj(v);
  const ev = obj(r.evidence);
  const single_truth = normalizeSingleTruth(r.single_truth);
  return {
    id: text(r.id),
    title: text(r.title, "Untitled capability"),
    title_zh: optText(r.title_zh),
    summary: optText(r.summary),
    summary_zh: optText(r.summary_zh),
    parent: optText(r.parent),
    kind: pick(FEATURE_KINDS, r.kind, "capability"),
    tags: strings(r.tags),
    files: strings(r.files),
    relations: list(r.relations)
      .map(normalizeRelation)
      .filter((x): x is FeatureRelation => x !== null),
    derives_from: strings(r.derives_from),
    state: pick(STATES, r.state, "planned"),
    iteration: pick(ITERATIONS, r.iteration, "pending"),
    implemented: bool(r.implemented),
    verified: bool(r.verified),
    live: bool(r.live),
    complete: bool(r.complete),
    objectives: numbers(r.objectives),
    objective_rows: list(r.objective_rows).map(normalizeObjective),
    sources: list(r.sources).map(normalizeSource),
    owner: normalizeOwner(r.owner),
    last_owner: normalizeOwner(r.last_owner),
    unowned: bool(r.unowned),
    blocked: normalizeBlocker(r.blocked),
    gaps: list(r.gaps).map(normalizeGap),
    evidence: {
      tasks_total: num(ev.tasks_total),
      tasks: list(ev.tasks).map(normalizeTask),
      landings: list(ev.landings).map(normalizeLanding),
      verifications: list(ev.verifications).map(normalizeVerification),
      deploy: normalizeDeploy(ev.deploy),
      last_deploy: normalizeDeploy(ev.last_deploy),
      newest_landing_at_ms: optNum(ev.newest_landing_at_ms),
    },
    release_evidence: normalizeFeatureReleaseEvidence(r.release_evidence, single_truth),
    single_truth,
  };
}

function normalizeMission(v: unknown): FeatureMission {
  const r = obj(v);
  const mapping = obj(r.mapping);
  const counts = obj(r.counts);
  const resident = r.resident == null ? null : obj(r.resident);
  const features = list(r.features).map(normalizeFeature);
  return {
    id: num(r.id),
    text: text(r.text),
    text_zh: optText(r.text_zh),
    state: text(r.state, "open"),
    halted: optText(r.halted),
    baseline: optText(r.baseline),
    sources: list(r.sources).filter((s): s is string => typeof s === "string"),
    gate: optText(r.gate),
    accept: text(r.accept, "review"),
    resident: resident && {
      name: optText(resident.name),
      session_id: optText(resident.session_id),
      state: optText(resident.state),
    },
    gate_rejections: num(r.gate_rejections),
    gate_aborts: num(r.gate_aborts),
    backlog: optText(r.backlog),
    backlog_mode: pickNull(BACKLOG_MODES, r.backlog_mode),
    backlog_configured_path: optText(r.backlog_configured_path),
    backlog_error: optText(r.backlog_error),
    source: r.source == null ? null : normalizeSource(r.source),
    intent: list(r.intent)
      .map(normalizeIntentClause)
      .filter((c): c is IntentClause => c !== null),
    mapping: {
      kind: mapping.kind === "file" ? "file" : "objectives",
      path: optText(mapping.path),
      error: optText(mapping.error),
      live: mapping.live === true,
      head: optText(mapping.head),
    },
    truth_supported: r.truth_supported == null ? true : bool(r.truth_supported),
    blocker: normalizeBlocker(r.blocker),
    release_evidence: normalizeMissionReleaseEvidence(r.release_evidence),
    counts: {
      features: num(counts.features, features.length),
      planned: num(counts.planned),
      implemented: num(counts.implemented),
      verified: num(counts.verified),
      live: num(counts.live),
      blocked: num(counts.blocked),
      unowned: num(counts.unowned),
      complete: num(counts.complete),
    },
    graph: normalizeMissionGraph(r.graph, features),
    features,
    unmapped: list(r.unmapped).map(normalizeObjective),
  };
}

export function normalizeFeatureMap(value: unknown): FeatureMap {
  const r = obj(value);
  const i18n = isRecord(r.i18n)
    ? {
        zh_cached: num(r.i18n.zh_cached),
        zh_total: num(r.i18n.zh_total),
        zh_pending: num(r.i18n.zh_pending),
        translator_configured: bool(r.i18n.translator_configured),
      }
    : null;
  return {
    generated_at_ms: num(r.generated_at_ms),
    deploy: normalizeDeploy(r.deploy),
    live_anchor: normalizeDeploy(r.live_anchor),
    server_build_head: optText(r.server_build_head),
    missions: list(r.missions).map(normalizeMission),
    i18n,
  };
}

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

const STATE_ZH: Record<FeatureState, { label: string; blurb: string }> = {
  planned: { label: "规划中", blurb: "尚未落地代码：仅新建任务、PR 或 Issue 不算已实现" },
  implemented: { label: "已实现", blurb: "代码已合入主干源码，但尚未在运行产物中完成验证" },
  verified: { label: "已验证", blurb: "最近一次落地后已有验证通过记录，但尚未部署上线" },
  live: { label: "已上线", blurb: "最近一次落地之后已有成功部署记录" },
};

export const stateLabel = (s: FeatureState, locale: FeatureLocale): string =>
  locale === "zh" ? STATE_ZH[s].label : STATE_INFO[s].label;

export const stateBlurb = (s: FeatureState, locale: FeatureLocale): string =>
  locale === "zh" ? STATE_ZH[s].blurb : STATE_INFO[s].blurb;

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

const TRUTH_ZH: Record<FeatureTruthKind, { label: string; blurb: string }> = {
  undefined: { label: "未定义", blurb: "能力注册表中尚未声明原子验证规约" },
  unproven: { label: "待证明", blurb: "已声明验证规约，但尚无密码学验链证明或依赖未闭环" },
  verified: { label: "已验证", blurb: "候选提交及全部生产依赖均已通过密码学链式验证" },
  live: { label: "已上线", blurb: "密码学已验提交与当前生产部署锚点一致" },
  unverified_live_drift: {
    label: "线上缺证",
    blurb: "线上运行态声称包含该能力，但缺少密码学验证证明（缺证，不是运行故障）",
  },
};

export const featureTruthLabel = (kind: FeatureTruthKind, locale: FeatureLocale): string =>
  locale === "zh" ? TRUTH_ZH[kind].label : TRUTH_INFO[kind].label;

export const featureTruthBlurb = (kind: FeatureTruthKind, locale: FeatureLocale): string =>
  locale === "zh" ? TRUTH_ZH[kind].blurb : TRUTH_INFO[kind].blurb;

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
  if (landing.kind === "owner_landing")
    return `${zh ? "门禁内负责人落地" : "gated owner landing"}${commit}${at}`;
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
  const isNum = /^\d+$/.test(bare);
  switch (source.kind) {
    case "objective":
      return `Objective ${ref.replace(/^objective:/, "")}`;
    case "verification":
      return `Verification ${ref.replace(/^verification:/, "")}`;
    case "mission":
      return `Mission ${ref.replace(/^mission:/, "")}`;
    case "task":
      return `Task #${ref.replace(/^task:/, "")}`;
    case "deploy":
      return `Deploy #${ref.replace(/^deploy:/, "")}`;
    case "issue":
      return isNum ? `Issue #${bare}` : `Issue ${bare}`;
    case "pr":
      return isNum ? `PR #${bare}` : `PR ${bare}`;
    case "request":
      return "Owner request";
    default:
      return `${source.kind} ${bare}`;
  }
}

export const isExternal = (source: FeatureSource): boolean => !source.native && source.url !== null;

export function newestVerification(feature: Feature): FeatureVerification | null {
  let newest: FeatureVerification | null = null;
  for (const v of feature.evidence.verifications) {
    if (v.result !== "none" && (newest === null || (v.at_ms ?? 0) > (newest.at_ms ?? 0)))
      newest = v;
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
  if (newest.result !== "pass")
    return zh ? `${by} 的验证结果：${newest.result}` : `verification ${newest.result} by ${by}`;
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
          if (shortMain && shortCur)
            return `旧基线 ${shortMain} 的${chk}检查曾失败（当前已推进至 ${shortCur}，等待复测）`;
          return `${shortMain ? `旧基线 ${shortMain} ` : "历史基线"}的${chk}检查曾失败（等待复测）`;
        }
        const cnt = blocker.failure_count > 0 ? `（${blocker.failure_count} 项失败）` : "";
        return `主干${shortMain ? ` ${shortMain} ` : ""}检查${chk}失败${cnt}`;
      }
      if (blocker.stale) {
        return `main was red${blocker.scenario ? ` on ${blocker.scenario}` : ""}${shortMain ? ` at ${shortMain}` : ""}${shortCur ? ` (now at ${shortCur}, awaiting re-check)` : " (awaiting re-check)"}`;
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

export function ownerText(owner: FeatureOwner | null): string | null {
  if (owner === null) return null;
  return `${owner.agent_id ?? owner.session_id ?? "unknown agent"} · task #${owner.task ?? "?"} (${owner.state})`;
}
