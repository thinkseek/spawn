import {
  isRecord,
  readObject as object,
  readList as list,
  readText as text,
  readOptionalText as optionalText,
  readNumber as number,
  readOptionalNumber as optionalNumber,
  readBool as bool,
  readStrings as strings,
  readNumbers as numbers,
} from "./wire.ts";
// Read model of the Feature map page: what a mission's capabilities are and
// how far each has got (`/api/features`, spawn serve's feature_map module).
// Every field is normalized, so a server that omits one renders an empty
// value instead of crashing the page.
//
// The page never derives a state of its own: the server computes it from
// Spawn's records, and the four booleans stay separate here. A live
// capability that nobody verified is shown live with "never verified"
// beside it, not quietly as verified.

export const STATES = ["planned", "implemented", "verified", "live"] as const;
export type FeatureState = (typeof STATES)[number];

/** Canonical single-truth verification verdict per node (closed ADT matching
 * `serve::feature_map::chain_proof::FeatureTruth`). */
export const FEATURE_TRUTH_KINDS = [
  "undefined",
  "unproven",
  "verified",
  "live",
  "unverified_live_drift",
] as const;
export type FeatureTruthKind = (typeof FEATURE_TRUTH_KINDS)[number];

/** Why a defined feature is not proven yet (`serve::feature_map::chain_proof::EvidenceGap`).
 *  One kind per missing-evidence cause, so the card names the gap and the next
 *  step instead of rendering every absence the same way. */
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

/** Where a capability sits in the work, apart from how far its evidence got
 * (`FeatureState`): a task in flight, verified and clear, or still wanting
 * verification or work. */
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

/** One closed root intent clause anchoring a mission's feature map
 * (`serve::feature_coverage::IntentClause`). A capability names the
 * clauses it serves in `derives_from`. */
export interface IntentClause {
  id: string;
  statement: string;
  examples: string[];
  counterexamples: string[];
}

/** The feature map's root-intent selection: every capability, or the ones
 * deriving from one clause. */
export type IntentFilter = { kind: "all" } | { kind: "clause"; clause_id: string };

/** What one root intent clause currently covers: the capabilities derived
 * from it and how far their single-truth verdicts got. */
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
  /** What the state proves, in one line. */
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
    blurb: "Verification spec exists, but lacks a cryptographically verified chain or proven dependencies",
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
    blurb: "Live deployment claims this feature without a cryptographic verification proof; this is missing evidence, not a runtime failure",
    badge: "bg-wait-tint text-warning ring-warning/30",
    dot: "bg-wait-mark",
  },
};

export interface FeatureSource {
  kind: string;
  ref: string;
  url: string | null;
  title: string | null;
  /** A record Spawn holds, not an external link. */
  native: boolean;
  /** The native record is present (an external source is never linked). */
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
  /** The pull request a `main_commit` landing merged, when its subject names one. */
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

/** A deploy version as release evidence names it: event, commit, time. */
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

/** The task-line baseline in force, signed by a trusted verifier or not. */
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

/** Attributable per-feature or mission online runtime observation: missing or
 *  expired observations stay strictly `unknown`, never inferred as a failure. */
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

/** The four evidence kinds kept apart on one feature: deploy version,
 *  task-line baseline, verification with its source, and runtime. */
export interface FeatureReleaseEvidence {
  deploy: EvidenceDeploy | null;
  baseline: EvidenceBaseline | null;
  verification: FeatureVerificationEvidence;
  runtime: FeatureRuntimeEvidence;
}

/** A mission's release evidence: the same four kinds, with verification
 *  counts instead of one feature's commit. */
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

/** An objective's key algebraic-data-type details: a summary, the types it
 * introduces and the invariants the work must preserve. */
export interface ObjectiveAdtContract {
  summary: string;
  types: string[];
  invariants: string[];
}

/** A server's `adt_contract`, or null when it is absent or malformed: a
 * contract without a summary is no contract, so it fails closed. */
export function normalizeAdtContract(value: unknown): ObjectiveAdtContract | null {
  if (!isRecord(value)) return null;
  const summary = optionalText(value.summary)?.trim();
  if (!summary) return null;
  const entries = (items: unknown) =>
    strings(items)
      .map((item) => item.trim())
      .filter((item) => item !== "");
  return {
    summary,
    types: entries(value.types),
    invariants: entries(value.invariants),
  };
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
  /** Root intent clause ids this capability derives from (Rule ①). */
  derives_from: string[];
  state: FeatureState;
  /** Where the work sits, apart from `state`: iterating, stable, or pending. */
  iteration: FeatureIteration;
  /** Whether a landing exists: planned is its negation, not a fact of its
   * own (the server still writes `planned` for older readers). */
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
  /** The four evidence kinds, kept apart from the closed single-truth verdict. */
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
  /** Why the backlog could not be read, or null: without it the map is empty. */
  backlog_error: string | null;
  source: FeatureSource | null;
  mapping: FeatureMapping;
  /** Root intent clauses of the mission's registry (Rule ①); empty for a
   * plain mapping, the objectives fallback, or a legacy server. */
  intent: IntentClause[];
  /** Whether this mission maps a readable code feature registry and therefore
   *  has a `/api/features/truth?mission=<id>` target. `false` for non-code
   *  objectives-only missions (e.g. Mission #2 Media). Older servers omit the
   *  field; the normalizer defaults it to `true` (legacy fetch behaviour). */
  truth_supported: boolean;
  blocker: FeatureBlocker | null;
  /** Deploy version, baseline, verification counts and runtime, kept apart. */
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
  /** The commit the backend's feature data is bound to (release landings head
   *  or newest successful deploy head); null when the host knows no build. */
  server_build_head: string | null;
  missions: FeatureMission[];
  i18n: FeatureMapI18n | null;
}

/** Closed discriminated model of one mission's feature-map contract. The
 *  discriminator is the server's `truth_supported` flag: a code-registry
 *  mission has dependency truth to fetch; a non-code mission (objectives-only,
 *  like the Media board) has none and the view must not call the truth route
 *  (which answers 400 `no_features_registry`). */
export type MissionFeatureModel =
  | {
      kind: "code-registry";
      missionId: number;
      truthSupported: true;
      mappingKind: FeatureMapping["kind"];
    }
  | {
      kind: "non-code";
      missionId: number;
      truthSupported: false;
      mappingKind: "objectives";
    };

/** Project a normalized mission into the closed {@link MissionFeatureModel}.
 *  A missing/legacy `truth_supported` (older server) is treated as supported
 *  so the pre-existing truth fetch keeps working. */
export function missionFeatureModel(
  mission: Pick<FeatureMission, "id" | "truth_supported" | "mapping"> | null,
): MissionFeatureModel | null {
  if (!mission) return null;
  if (mission.truth_supported === false) {
    return { kind: "non-code", missionId: mission.id, truthSupported: false, mappingKind: "objectives" };
  }
  return {
    kind: "code-registry",
    missionId: mission.id,
    truthSupported: true,
    mappingKind: mission.mapping.kind,
  };
}

/** Whether the `/api/features/truth` enrichment may be fetched for a mission. */
export function missionTruthSupported(
  mission: Pick<FeatureMission, "truth_supported"> | null,
): boolean {
  return mission?.truth_supported !== false;
}

function stateOf(value: unknown): FeatureState {
  return STATES.includes(value as FeatureState) ? (value as FeatureState) : "planned";
}

/** The server's iteration, or pending when a reader predates the field: a
 * capability is never shown as stable without the server saying so. */
function iterationOf(value: unknown): FeatureIteration {
  return ITERATIONS.includes(value as FeatureIteration) ? (value as FeatureIteration) : "pending";
}

function featureKindOf(value: unknown): FeatureKind {
  return FEATURE_KINDS.includes(value as FeatureKind) ? (value as FeatureKind) : "capability";
}

function normalizeRelation(value: unknown): FeatureRelation | null {
  const raw = object(value);
  const kind = raw.kind;
  const target = optionalText(raw.target);
  if (!RELATION_KINDS.includes(kind as RelationKind) || target === null) return null;
  return {
    kind: kind as RelationKind,
    target,
    label: optionalText(raw.label),
  };
}

/** A root intent clause, or null when it names no id or statement: a
 * malformed clause is dropped rather than rendered as an empty row. */
function normalizeIntentClause(value: unknown): IntentClause | null {
  const raw = object(value);
  const id = optionalText(raw.id);
  const statement = optionalText(raw.statement);
  if (id === null || statement === null) return null;
  return {
    id,
    statement,
    examples: strings(raw.examples),
    counterexamples: strings(raw.counterexamples),
  };
}

export function emptySingleTruthCounts(): SingleTruthCounts {
  return {
    undefined: 0,
    unproven: 0,
    verified: 0,
    live: 0,
    unverified_live_drift: 0,
  };
}

export function countSingleTruth(
  features: ReadonlyArray<Pick<Feature, "single_truth">>,
): SingleTruthCounts {
  const result = emptySingleTruthCounts();
  for (const feature of features) {
    result[feature.single_truth.kind] += 1;
  }
  return result;
}

function normalizeSingleTruthCounts(
  rawCounts: unknown,
  features: ReadonlyArray<Pick<Feature, "single_truth">>,
): SingleTruthCounts {
  if (isRecord(rawCounts)) {
    const raw = object(rawCounts);
    return {
      undefined: number(raw.undefined),
      unproven: number(raw.unproven),
      verified: number(raw.verified),
      live: number(raw.live),
      unverified_live_drift: number(raw.unverified_live_drift),
    };
  }
  return countSingleTruth(features);
}

function normalizeMissionGraph(
  value: unknown,
  features: ReadonlyArray<Pick<Feature, "single_truth">> = [],
): FeatureMissionGraph {
  const raw = object(value);
  const sharedRaw = object(raw.shared_files);
  const shared_files: Record<string, string[]> = {};
  for (const [file, owners] of Object.entries(sharedRaw)) {
    const ownerIds = strings(owners);
    if (file !== "" && ownerIds.length > 0) {
      shared_files[file] = ownerIds;
    }
  }
  return {
    relations_total: number(raw.relations_total),
    files_indexed: number(raw.files_indexed),
    shared_files,
    hierarchy_roots: strings(raw.hierarchy_roots),
    single_truth_counts: normalizeSingleTruthCounts(raw.single_truth_counts, features),
    single_truth_root_proof_hash: optionalText(raw.single_truth_root_proof_hash),
  };
}

function normalizeGate(value: unknown): FeatureGate {
  const raw = object(value);
  return {
    verdict: text(raw.verdict, "unknown"),
    reason: optionalText(raw.reason),
    at_ms: optionalNumber(raw.at_ms),
  };
}

function normalizeSource(value: unknown): FeatureSource {
  const raw = object(value);
  return {
    kind: text(raw.kind, "link"),
    ref: text(raw.ref),
    url: optionalText(raw.url),
    title: optionalText(raw.title),
    native: bool(raw.native),
    linked: bool(raw.linked),
  };
}

function normalizeTask(value: unknown): FeatureTask {
  const raw = object(value);
  const review = object(raw.review);
  return {
    id: optionalNumber(raw.id),
    state: text(raw.state, "unknown"),
    kind: optionalText(raw.kind),
    agent_id: optionalText(raw.agent_id),
    session_id: optionalText(raw.session_id),
    objective: optionalNumber(raw.objective),
    revisions: number(raw.revisions),
    candidate: optionalText(raw.candidate),
    base: optionalText(raw.base),
    updated_at_ms: optionalNumber(raw.updated_at_ms),
    review: {
      note: optionalText(review.note),
      accepted: bool(review.accepted),
      sent_back: bool(review.sent_back),
      last_gate:
        review.last_gate === null || review.last_gate === undefined
          ? null
          : normalizeGate(review.last_gate),
    },
    gates: list(raw.gates).map(normalizeGate),
  };
}

function normalizeLanding(value: unknown): FeatureLanding {
  const raw = object(value);
  return {
    objective: optionalNumber(raw.objective),
    task: optionalNumber(raw.task),
    kind: text(raw.kind, "landed"),
    at_ms: optionalNumber(raw.at_ms),
    event: optionalNumber(raw.event),
    commit: optionalText(raw.commit),
    base: optionalText(raw.base),
    pr: optionalNumber(raw.pr),
  };
}

function normalizeVerification(value: unknown): FeatureVerification {
  const raw = object(value);
  return {
    objective: optionalNumber(raw.objective),
    result: text(raw.result, "none"),
    by: optionalText(raw.by),
    how: optionalText(raw.how),
    at_ms: optionalNumber(raw.at_ms),
    event: optionalNumber(raw.event),
  };
}

function normalizeDeploy(value: unknown): FeatureDeploy | null {
  if (value === null || value === undefined) return null;
  const raw = object(value);
  return {
    event: optionalNumber(raw.event),
    at_ms: optionalNumber(raw.at_ms),
    ok: bool(raw.ok),
    head: optionalText(raw.head),
    by: optionalText(raw.by),
    reason: optionalText(raw.reason),
  };
}

function normalizeGap(value: unknown): FeatureGap {
  const raw = object(value);
  return {
    kind: text(raw.kind, "gap"),
    objectives: numbers(raw.objectives),
    detail: optionalText(raw.detail),
  };
}

function normalizeBlocker(value: unknown): FeatureBlocker | null {
  if (value === null || value === undefined) return null;
  const raw = object(value);
  const kind = text(raw.kind);
  if (!kind) return null;
  const failures = strings(raw.failures);
  return {
    kind,
    reason: optionalText(raw.reason),
    event: optionalNumber(raw.event),
    at_ms: optionalNumber(raw.at_ms),
    task: optionalNumber(raw.task),
    agent_id: optionalText(raw.agent_id),
    session_id: optionalText(raw.session_id),
    scenario: optionalText(raw.scenario),
    since_ms: optionalNumber(raw.since_ms),
    red_ms: optionalNumber(raw.red_ms),
    probed_ms: optionalNumber(raw.probed_ms),
    main: optionalText(raw.main),
    current_main: optionalText(raw.current_main),
    stale: bool(raw.stale),
    failure_count: number(raw.failure_count, failures.length),
    failures,
  };
}

function normalizeOwner(value: unknown): FeatureOwner | null {
  if (value === null || value === undefined) return null;
  const raw = object(value);
  return {
    task: optionalNumber(raw.task),
    agent_id: optionalText(raw.agent_id),
    session_id: optionalText(raw.session_id),
    kind: optionalText(raw.kind),
    state: text(raw.state, "unknown"),
    since_ms: optionalNumber(raw.since_ms),
  };
}

function normalizeObjective(value: unknown): FeatureObjective {
  const raw = object(value);
  return {
    id: optionalNumber(raw.id) ?? optionalNumber(raw.objective),
    title: optionalText(raw.title),
    status: optionalText(raw.status),
    adt_contract: normalizeAdtContract(raw.adt_contract),
  };
}

function backlogModeOf(value: unknown): BacklogMode | null {
  return BACKLOG_MODES.includes(value as BacklogMode) ? (value as BacklogMode) : null;
}

function normalizeI18n(value: unknown): FeatureMapI18n | null {
  if (value === null || value === undefined || typeof value !== "object") return null;
  const raw = object(value);
  return {
    zh_cached: number(raw.zh_cached),
    zh_total: number(raw.zh_total),
    zh_pending: number(raw.zh_pending),
    translator_configured: bool(raw.translator_configured),
  };
}

function normalizeSingleTruth(rawTruth: unknown): FeatureTruth {
  if (!isRecord(rawTruth)) {
    return {
      kind: "unproven",
      reason: "missing or malformed single_truth payload",
    };
  }
  switch (rawTruth.kind) {
    case "undefined":
      return { kind: "undefined" };
    case "unproven": {
      const missing_children = strings(rawTruth.missing_children);
      const unverified_dependencies = strings(rawTruth.unverified_dependencies);
      const cause = EVIDENCE_GAPS.includes(rawTruth.cause as EvidenceGapKind)
        ? (rawTruth.cause as EvidenceGapKind)
        : undefined;
      const next_step = optionalText(rawTruth.next_step)?.trim() || undefined;
      return {
        kind: "unproven",
        reason: text(rawTruth.reason, "unproven"),
        ...(missing_children.length > 0 ? { missing_children } : {}),
        ...(unverified_dependencies.length > 0 ? { unverified_dependencies } : {}),
        ...(cause ? { cause } : {}),
        ...(next_step ? { next_step } : {}),
      };
    }
    case "verified": {
      const commit = optionalText(rawTruth.commit);
      const proof_hash = optionalText(rawTruth.proof_hash);
      if (commit && proof_hash) {
        return { kind: "verified", commit, proof_hash };
      }
      return {
        kind: "unproven",
        reason: "malformed verified single_truth payload (missing commit or proof_hash)",
      };
    }
    case "live": {
      const commit = optionalText(rawTruth.commit);
      const proof_hash = optionalText(rawTruth.proof_hash);
      const deploy_event = optionalNumber(rawTruth.deploy_event);
      if (commit && proof_hash && deploy_event !== null) {
        return { kind: "live", commit, proof_hash, deploy_event };
      }
      return {
        kind: "unproven",
        reason: "malformed live single_truth payload (missing commit, proof_hash, or deploy_event)",
      };
    }
    case "unverified_live_drift": {
      const deploy_event = optionalNumber(rawTruth.deploy_event);
      if (deploy_event === null) {
        return {
          kind: "unproven",
          reason: "malformed unverified_live_drift single_truth payload (missing deploy_event)",
        };
      }
      return {
        kind: "unverified_live_drift",
        deploy_event,
        reason: text(rawTruth.reason, "live deployment lacks cryptographic verification proof"),
      };
    }
    default:
      return {
        kind: "unproven",
        reason: "unknown single_truth kind",
      };
  }
}

function normalizeEvidenceDeploy(value: unknown): EvidenceDeploy | null {
  if (!isRecord(value)) return null;
  return {
    event: optionalNumber(value.event),
    head: optionalText(value.head),
    at_ms: optionalNumber(value.at_ms),
  };
}

function normalizeEvidenceBaseline(value: unknown): EvidenceBaseline | null {
  if (!isRecord(value)) return null;
  const commit = optionalText(value.commit);
  if (!commit) return null;
  const ttl_state = BASELINE_TTL_STATES.includes(value.ttl_state as BaselineTtlState)
    ? (value.ttl_state as BaselineTtlState)
    : null;
  const issued_at_ms = optionalNumber(value.issued_at_ms);
  const expires_at_ms = optionalNumber(value.expires_at_ms);
  const rollback_grace_until_ms = optionalNumber(value.rollback_grace_until_ms);
  const stale_reason = optionalText(value.stale_reason);
  return {
    commit,
    signed: bool(value.signed),
    ...(issued_at_ms !== null ? { issued_at_ms } : {}),
    ...(expires_at_ms !== null ? { expires_at_ms } : {}),
    at_ms: optionalNumber(value.at_ms),
    ...(ttl_state !== null ? { ttl_state } : {}),
    ...(rollback_grace_until_ms !== null ? { rollback_grace_until_ms } : {}),
    ...(stale_reason !== null ? { stale_reason } : {}),
    rejected: optionalText(value.rejected),
  };
}

const RUNTIME_STATES = ["unknown", "red", "healthy"] as const;
const RUNTIME_TARGET_KINDS = ["scenario", "file", "route"] as const;

function normalizeRuntimeEvidence(value: unknown): FeatureRuntimeEvidence {
  if (!isRecord(value)) return { state: "unknown", source: "none" };
  const state = RUNTIME_STATES.includes(value.state as FeatureRuntimeEvidence["state"])
    ? (value.state as FeatureRuntimeEvidence["state"])
    : "unknown";
  const target_kind = RUNTIME_TARGET_KINDS.includes(
    value.target_kind as NonNullable<FeatureRuntimeEvidence["target_kind"]>,
  )
    ? (value.target_kind as NonNullable<FeatureRuntimeEvidence["target_kind"]>)
    : null;
  const target = optionalText(value.target);
  const commit = optionalText(value.commit);
  const detail = optionalText(value.detail);
  const expires_at_ms = optionalNumber(value.expires_at_ms);
  const observed_features = optionalNumber(value.observed_features);
  const healthy_features = optionalNumber(value.healthy_features);
  const red_features = optionalNumber(value.red_features);
  const unobserved_features = optionalNumber(value.unobserved_features);
  return {
    state,
    source: text(value.source, "none"),
    ...(target_kind !== null ? { target_kind } : {}),
    ...(target !== null ? { target } : {}),
    ...(commit !== null ? { commit } : {}),
    ...(optionalText(value.scenario) ? { scenario: optionalText(value.scenario) } : {}),
    ...(optionalText(value.main) ? { main: optionalText(value.main) } : {}),
    ...(optionalText(value.current_main) ? { current_main: optionalText(value.current_main) } : {}),
    ...(optionalNumber(value.at_ms) !== null ? { at_ms: optionalNumber(value.at_ms) } : {}),
    ...(optionalNumber(value.probed_ms) !== null ? { probed_ms: optionalNumber(value.probed_ms) } : {}),
    ...(expires_at_ms !== null ? { expires_at_ms } : {}),
    ...(detail !== null ? { detail } : {}),
    ...(value.stale === true ? { stale: true } : {}),
    ...(strings(value.failures).length > 0 ? { failures: strings(value.failures) } : {}),
    ...(observed_features !== null ? { observed_features } : {}),
    ...(healthy_features !== null ? { healthy_features } : {}),
    ...(red_features !== null ? { red_features } : {}),
    ...(unobserved_features !== null ? { unobserved_features } : {}),
  };
}

function normalizeFeatureReleaseEvidence(
  value: unknown,
  truth: FeatureTruth,
): FeatureReleaseEvidence {
  const raw = object(value);
  const verification = object(raw.verification);
  return {
    deploy: normalizeEvidenceDeploy(raw.deploy),
    baseline: normalizeEvidenceBaseline(raw.baseline),
    verification: {
      state: text(verification.state, truth.kind),
      commit: optionalText(verification.commit),
      proof_hash: optionalText(verification.proof_hash),
      source: text(verification.source, "none"),
    },
    runtime: normalizeRuntimeEvidence(raw.runtime),
  };
}

function normalizeMissionReleaseEvidence(value: unknown): MissionReleaseEvidence {
  const raw = object(value);
  const verification = object(raw.verification);
  return {
    deploy: normalizeEvidenceDeploy(raw.deploy),
    baseline: normalizeEvidenceBaseline(raw.baseline),
    verification: {
      state: text(verification.state, "unproven"),
      counts: normalizeSingleTruthCounts(verification.counts, []),
      root_proof_hash: optionalText(verification.root_proof_hash),
      source: text(verification.source, "none"),
    },
    runtime: normalizeRuntimeEvidence(raw.runtime),
  };
}

function normalizeFeature(value: unknown): Feature {
  const raw = object(value);
  const evidence = object(raw.evidence);
  const state = stateOf(raw.state);
  const implemented = bool(raw.implemented);
  const verified = bool(raw.verified);
  const live = bool(raw.live);
  const evidenceDeploy = normalizeDeploy(evidence.deploy);
  const single_truth = normalizeSingleTruth(raw.single_truth);
  const release_evidence = normalizeFeatureReleaseEvidence(raw.release_evidence, single_truth);
  return {
    id: text(raw.id),
    title: text(raw.title, "Untitled capability"),
    title_zh: optionalText(raw.title_zh),
    summary: optionalText(raw.summary),
    summary_zh: optionalText(raw.summary_zh),
    parent: optionalText(raw.parent),
    kind: featureKindOf(raw.kind),
    tags: strings(raw.tags),
    files: strings(raw.files),
    relations: list(raw.relations)
      .map(normalizeRelation)
      .filter((rel): rel is FeatureRelation => rel !== null),
    derives_from: strings(raw.derives_from),
    state,
    iteration: iterationOf(raw.iteration),
    // The server's booleans, not the state's: live does not imply verified.
    implemented,
    verified,
    live,
    complete: bool(raw.complete),
    objectives: numbers(raw.objectives),
    objective_rows: list(raw.objective_rows).map(normalizeObjective),
    sources: list(raw.sources).map(normalizeSource),
    owner: normalizeOwner(raw.owner),
    last_owner: normalizeOwner(raw.last_owner),
    unowned: bool(raw.unowned),
    blocked: normalizeBlocker(raw.blocked),
    gaps: list(raw.gaps).map(normalizeGap),
    evidence: {
      tasks_total: number(evidence.tasks_total),
      tasks: list(evidence.tasks).map(normalizeTask),
      landings: list(evidence.landings).map(normalizeLanding),
      verifications: list(evidence.verifications).map(normalizeVerification),
      deploy: evidenceDeploy,
      last_deploy: normalizeDeploy(evidence.last_deploy),
      newest_landing_at_ms: optionalNumber(evidence.newest_landing_at_ms),
    },
    release_evidence,
    single_truth,
  };
}

function normalizeMission(value: unknown): FeatureMission {
  const raw = object(value);
  const mapping = object(raw.mapping);
  const counts = object(raw.counts);
  const resident = raw.resident === null || raw.resident === undefined ? null : object(raw.resident);
  const features = list(raw.features).map(normalizeFeature);
  return {
    id: number(raw.id),
    text: text(raw.text),
    text_zh: optionalText(raw.text_zh),
    state: text(raw.state, "open"),
    halted: optionalText(raw.halted),
    baseline: optionalText(raw.baseline),
    sources: list(raw.sources).filter((source): source is string => typeof source === "string"),
    gate: optionalText(raw.gate),
    accept: text(raw.accept, "review"),
    resident: resident && {
      name: optionalText(resident.name),
      session_id: optionalText(resident.session_id),
      state: optionalText(resident.state),
    },
    gate_rejections: number(raw.gate_rejections),
    gate_aborts: number(raw.gate_aborts),
    backlog: optionalText(raw.backlog),
    backlog_mode: backlogModeOf(raw.backlog_mode),
    backlog_configured_path: optionalText(raw.backlog_configured_path),
    backlog_error: optionalText(raw.backlog_error),
    source: raw.source === null || raw.source === undefined ? null : normalizeSource(raw.source),
    intent: list(raw.intent)
      .map(normalizeIntentClause)
      .filter((clause): clause is IntentClause => clause !== null),
    mapping: {
      kind: mapping.kind === "file" ? "file" : "objectives",
      path: optionalText(mapping.path),
      error: optionalText(mapping.error),
      live: mapping.live === true,
      head: optionalText(mapping.head),
    },
    // New servers always send the bool; older payloads omit it and default
    // to true so the truth enrichment keeps its legacy fetch behaviour.
    truth_supported: raw.truth_supported == null ? true : bool(raw.truth_supported),
    blocker: normalizeBlocker(raw.blocker),
    release_evidence: normalizeMissionReleaseEvidence(raw.release_evidence),
    counts: {
      features: number(counts.features, features.length),
      planned: number(counts.planned),
      implemented: number(counts.implemented),
      verified: number(counts.verified),
      live: number(counts.live),
      blocked: number(counts.blocked),
      unowned: number(counts.unowned),
      complete: number(counts.complete),
    },
    graph: normalizeMissionGraph(raw.graph, features),
    features,
    unmapped: list(raw.unmapped).map(normalizeObjective),
  };
}

export function normalizeFeatureMap(value: unknown): FeatureMap {
  const raw = object(value);
  const live_anchor = normalizeDeploy(raw.live_anchor);
  return {
    generated_at_ms: number(raw.generated_at_ms),
    deploy: normalizeDeploy(raw.deploy),
    live_anchor,
    server_build_head: optionalText(raw.server_build_head),
    missions: list(raw.missions).map(normalizeMission),
    i18n: normalizeI18n(raw.i18n),
  };
}

/** Human-readable localized capability title (backend Chinese cache when `locale === "zh"`). */
export function featureTitle(
  feature: Pick<Feature, "title" | "title_zh">,
  locale: FeatureLocale,
): string {
  return locale === "zh" && feature.title_zh ? feature.title_zh : feature.title;
}

/** Human-readable localized capability summary (backend Chinese cache when `locale === "zh"`). */
export function featureSummary(
  feature: Pick<Feature, "summary" | "summary_zh">,
  locale: FeatureLocale,
): string | null {
  return locale === "zh" && feature.summary_zh ? feature.summary_zh : feature.summary;
}

/** Localized mission heading text. */
export function missionText(
  mission: Pick<FeatureMission, "text" | "text_zh">,
  locale: FeatureLocale,
): string {
  return locale === "zh" && mission.text_zh ? mission.text_zh : mission.text;
}

const STATE_ZH: Record<FeatureState, { label: string; blurb: string }> = {
  planned: {
    label: "规划中",
    blurb: "尚未落地代码：仅新建任务、PR 或 Issue 不算已实现",
  },
  implemented: {
    label: "已实现",
    blurb: "代码已合入主干源码，但尚未在运行产物中完成验证",
  },
  verified: {
    label: "已验证",
    blurb: "最近一次落地后已有验证通过记录，但尚未部署上线",
  },
  live: {
    label: "已上线",
    blurb: "最近一次落地之后已有成功部署记录",
  },
};

export function stateLabel(state: FeatureState, locale: FeatureLocale): string {
  return locale === "zh" ? STATE_ZH[state].label : STATE_INFO[state].label;
}

export function stateBlurb(state: FeatureState, locale: FeatureLocale): string {
  return locale === "zh" ? STATE_ZH[state].blurb : STATE_INFO[state].blurb;
}

const ITERATION_INFO: Record<FeatureIteration, { zh: string; en: string }> = {
  iterating: { zh: "迭代中", en: "Iterating" },
  stable: { zh: "已稳定", en: "Stable" },
  pending: { zh: "待验证", en: "Unverified" },
};

/** Where the capability sits in the work, in the reader's language. */
export function iterationLabel(iteration: FeatureIteration, locale: FeatureLocale): string {
  const info = ITERATION_INFO[iteration];
  return locale === "zh" ? info.zh : info.en;
}

/** The capabilities in one layer, iterating first; an unknown iteration is
 * pending, so a capability never disappears from the page. */
export function groupByIteration(features: Feature[]): Array<{
  iteration: FeatureIteration;
  features: Feature[];
}> {
  return ITERATIONS.map((iteration) => ({
    iteration,
    features: features.filter((feature) => feature.iteration === iteration),
  }));
}

const RELATION_ZH: Record<RelationKind, { label: string; inverseLabel: string }> = {
  depends_on: { label: "依赖", inverseLabel: "被依赖" },
  blocks: { label: "阻塞", inverseLabel: "被阻塞" },
  implements: { label: "实现", inverseLabel: "由…实现" },
  extends: { label: "扩展", inverseLabel: "被扩展" },
  relates_to: { label: "关联", inverseLabel: "关联" },
  supersedes: { label: "替代", inverseLabel: "被替代" },
  verifies: { label: "验证", inverseLabel: "被验证" },
  documented_by: { label: "文档化", inverseLabel: "归档说明" },
  contains: { label: "包含", inverseLabel: "隶属于" },
};

export function relationLabel(
  kind: RelationKind,
  locale: FeatureLocale,
  inverse = false,
): string {
  if (locale === "zh") {
    return inverse ? RELATION_ZH[kind].inverseLabel : RELATION_ZH[kind].label;
  }
  const enFallback: Record<RelationKind, { label: string; inverseLabel: string }> = {
    depends_on: { label: "depends on", inverseLabel: "required by" },
    blocks: { label: "blocks", inverseLabel: "blocked by" },
    implements: { label: "implements", inverseLabel: "implemented by" },
    extends: { label: "extends", inverseLabel: "extended by" },
    relates_to: { label: "relates to", inverseLabel: "related to" },
    supersedes: { label: "supersedes", inverseLabel: "superseded by" },
    verifies: { label: "verifies", inverseLabel: "verified by" },
    documented_by: { label: "documented by", inverseLabel: "documents" },
    contains: { label: "contains", inverseLabel: "contained by" },
  };
  return inverse ? enFallback[kind].inverseLabel : enFallback[kind].label;
}

const FEATURE_KIND_ZH: Record<FeatureKind, string> = {
  domain: "领域",
  capability: "能力",
  initiative: "计划",
  slice: "切片",
  "research-initiative": "研究计划",
  subsystem: "子系统",
};

/** A capability kind in the reader's language (`domain` → `领域`). */
export function featureKindLabel(kind: FeatureKind, locale: FeatureLocale): string {
  return locale === "zh" ? FEATURE_KIND_ZH[kind] : kind;
}

/** The capabilities in one column each, planned first; an unknown state is
 * planned, so a capability never disappears from the page. */
export function groupByState(features: Feature[]): Array<{
  state: FeatureState;
  info: StateInfo;
  features: Feature[];
}> {
  return STATES.map((state) => ({
    state,
    info: STATE_INFO[state],
    features: features.filter((feature) => feature.state === state),
  }));
}

const TRUTH_ZH: Record<FeatureTruthKind, { label: string; blurb: string }> = {
  undefined: {
    label: "未定义",
    blurb: "能力注册表中尚未声明原子验证规约",
  },
  unproven: {
    label: "待证明",
    blurb: "已声明验证规约，但尚无密码学验链证明或依赖未闭环",
  },
  verified: {
    label: "已验证",
    blurb: "候选提交及全部生产依赖均已通过密码学链式验证",
  },
  live: {
    label: "已上线",
    blurb: "密码学已验提交与当前生产部署锚点一致",
  },
  unverified_live_drift: {
    label: "线上缺证",
    blurb: "线上运行态声称包含该能力，但缺少密码学验证证明（缺证，不是运行故障）",
  },
};

export function featureTruthLabel(kind: FeatureTruthKind, locale: FeatureLocale): string {
  return locale === "zh" ? TRUTH_ZH[kind].label : TRUTH_INFO[kind].label;
}

export function featureTruthBlurb(kind: FeatureTruthKind, locale: FeatureLocale): string {
  return locale === "zh" ? TRUTH_ZH[kind].blurb : TRUTH_INFO[kind].blurb;
}

export function featureTruthDetail(truth: FeatureTruth, locale: FeatureLocale): string {
  switch (truth.kind) {
    case "undefined":
      return locale === "zh" ? "未声明验证规约" : "No verification spec";
    case "unproven":
      return truth.reason;
    case "verified":
      return locale === "zh"
        ? `提交 ${truth.commit.slice(0, 8)} · 证明 ${truth.proof_hash.slice(0, 15)}…`
        : `commit ${truth.commit.slice(0, 8)} · proof ${truth.proof_hash.slice(0, 15)}…`;
    case "live":
      return locale === "zh"
        ? `提交 ${truth.commit.slice(0, 8)} · 部署 #${truth.deploy_event} · 证明 ${truth.proof_hash.slice(0, 15)}…`
        : `commit ${truth.commit.slice(0, 8)} · deploy #${truth.deploy_event} · proof ${truth.proof_hash.slice(0, 15)}…`;
    case "unverified_live_drift":
      return locale === "zh"
        ? `未验线上漂移${truth.deploy_event > 0 ? `（部署 #${truth.deploy_event}）` : ""}：${truth.reason}`
        : `unverified live drift${truth.deploy_event > 0 ? ` (deploy #${truth.deploy_event})` : ""}: ${truth.reason}`;
  }
}

export function groupByTruth(features: Feature[]): Array<{
  kind: FeatureTruthKind;
  info: StateInfo;
  features: Feature[];
}> {
  return FEATURE_TRUTH_KINDS.map((kind) => ({
    kind,
    info: TRUTH_INFO[kind],
    features: features.filter((feature) => feature.single_truth.kind === kind),
  }));
}

/** The capabilities a root-intent filter selects: every one, or those that
 * name `clause_id` among their `derives_from`. */
export function featuresForIntent(features: Feature[], filter: IntentFilter): Feature[] {
  return filter.kind === "all"
    ? features
    : features.filter((feature) => feature.derives_from.includes(filter.clause_id));
}

/** What one root intent clause covers: its derived capabilities and how
 * many reached a verified or live single-truth verdict. */
export function intentClauseSummary(features: Feature[], clauseId: string): IntentClauseSummary {
  const derived = featuresForIntent(features, { kind: "clause", clause_id: clauseId });
  return {
    total: derived.length,
    verified: derived.filter((feature) => feature.single_truth.kind === "verified").length,
    live: derived.filter((feature) => feature.single_truth.kind === "live").length,
  };
}

/** `4/003`: an objective's name in the mission. */
export function objectiveName(mission: number, objective: number | null): string {
  return objective === null ? "objective ?" : `${mission}/${String(objective).padStart(3, "0")}`;
}

/** What a mapping gap is about, in words: the objectives it names, or its
 * detail. */
export function gapText(gap: FeatureGap, mission: number, locale: FeatureLocale = "en"): string {
  const named = gap.objectives.map((objective) => objectiveName(mission, objective)).join(", ");
  // A gap of a capability that names no objective (a gated owner landing)
  // says what it is about in its detail, not in objective names.
  if (gap.objectives.length === 0 && gap.detail !== null) {
    if (gap.kind === "unverified" || gap.kind === "not_deployed") return gap.detail;
  }
  if (locale === "zh") {
    switch (gap.kind) {
      case "objective_missing":
        return `映射引用了 ${named}，但 backlog 中不存在`;
      case "not_landed":
        return `尚未落地：${named}`;
      case "unverified":
        return `已落地未验证：${named}`;
      case "verification_failed":
        return `验证失败：${named}`;
      case "not_deployed":
        return `在最近一次成功部署之后才落地：${named}`;
      case "no_deploy_record":
        return "没有部署记录：是否上线未知";
      case "live_not_observable":
        return "没有部署流水线发布此源码：无法观测是否上线";
      case "no_task":
        return "从未分配过任务";
      case "no_objective":
        return "未关联任何目标";
      case "accepted_without_landing":
        return "绕过门禁被接受：永远不会落地";
      default:
        return gap.detail ?? gap.kind;
    }
  }
  switch (gap.kind) {
    case "objective_missing":
      return `mapping names ${named}, not in the backlog`;
    case "not_landed":
      return `not landed: ${named}`;
    case "unverified":
      return `landed, not verified: ${named}`;
    case "verification_failed":
      return `verification failed: ${named}`;
    case "not_deployed":
      return `landed after the newest successful deploy: ${named}`;
    case "no_deploy_record":
      return "no deploy record: live is unknown";
    case "live_not_observable":
      return "no deploy ships this source: live is not observable";
    case "no_task":
      return "no task has ever been assigned";
    case "no_objective":
      return "names no objective";
    case "accepted_without_landing":
      return "accepted outside a gate: it never lands";
    default:
      return gap.detail ?? gap.kind;
  }
}

/** A landing in words, for the inspector and the map's cards alike:
 * `landed task #12 · <commit> · <when>`, `solved on the base a task`,
 * `gated owner landing · <commit> · <when>`, or `merged on main (PR #304) ·
 * <commit> · <when>`. `when` is the landing's relative time, empty when it
 * has none. An owner landing is a gated `spawn mission push`, and a commit
 * on main is a merge the release read, so neither names a task. */
export function landingLabel(
  landing: FeatureLanding,
  when: string,
  locale: FeatureLocale = "en",
): string {
  const commit = landing.commit ? ` · ${landing.commit.slice(0, 10)}` : "";
  const at = when ? ` · ${when}` : "";
  if (landing.kind === "main_commit") {
    const pr = landing.pr === null ? "" : ` (PR #${landing.pr})`;
    return locale === "zh" ? `已合并进主干${pr}${commit}${at}` : `merged on main${pr}${commit}${at}`;
  }
  if (locale === "zh") {
    if (landing.kind === "owner_landing") return `门禁内负责人落地${commit}${at}`;
    const task = landing.task === null ? "某任务" : `任务 #${landing.task}`;
    const solved = landing.kind === "solved_on_base" ? "已在基线上解决" : "已落地";
    return `${solved} ${task}${commit}${at}`;
  }
  if (landing.kind === "owner_landing") return `gated owner landing${commit}${at}`;
  const task = landing.task === null ? "a task" : `task #${landing.task}`;
  const solved = landing.kind === "solved_on_base" ? "solved on the base" : "landed";
  return `${solved} ${task}${commit}${at}`;
}

/** A source's short name: `Objective 4/003`, `Issue #63`, `Owner request`. */
export function sourceLabel(source: FeatureSource): string {
  const reference = source.ref;
  const bare = reference.startsWith(`${source.kind}:`)
    ? reference.slice(source.kind.length + 1)
    : reference;
  const number = /^\d+$/.test(bare) ? bare : null;
  switch (source.kind) {
    case "objective":
      return `Objective ${reference.replace(/^objective:/, "")}`;
    case "verification":
      return `Verification ${reference.replace(/^verification:/, "")}`;
    case "mission":
      return `Mission ${reference.replace(/^mission:/, "")}`;
    case "task":
      return `Task #${reference.replace(/^task:/, "")}`;
    case "deploy":
      return `Deploy #${reference.replace(/^deploy:/, "")}`;
    case "issue":
      return number ? `Issue #${number}` : `Issue ${bare}`;
    case "pr":
      return number ? `PR #${number}` : `PR ${bare}`;
    case "request":
      return "Owner request";
    default:
      return `${source.kind} ${bare}`;
  }
}

/** Whether an external source is a real link. */
export function isExternal(source: FeatureSource): boolean {
  return !source.native && source.url !== null;
}

/** The newest verification evidence, or null. */
export function newestVerification(feature: Feature): FeatureVerification | null {
  let newest: FeatureVerification | null = null;
  for (const verification of feature.evidence.verifications) {
    if (verification.result === "none") continue;
    if (
      newest === null ||
      (verification.at_ms ?? 0) > (newest.at_ms ?? 0)
    ) {
      newest = verification;
    }
  }
  return newest;
}

/** One line about verification: a live capability nobody verified says so. */
export function verificationNote(feature: Feature, locale: FeatureLocale = "en"): string {
  const newest = newestVerification(feature);
  if (locale === "zh") {
    const by = newest?.by ?? "某人";
    if (newest === null) return feature.live ? "从未验证" : "暂无验证记录";
    if (newest.result !== "pass") return `${by} 的验证结果：${newest.result}`;
    if (!feature.implemented) return `最近一次通过由 ${by} 给出；另有目标尚未落地`;
    if (!feature.verified) return `最近一次通过由 ${by} 给出；另有已落地目标未验证`;
    return `已由 ${by} 验证`;
  }
  if (newest === null) {
    return feature.live ? "never verified" : "no verification recorded";
  }
  if (newest.result !== "pass") {
    return `verification ${newest.result} by ${newest.by ?? "someone"}`;
  }
  // The newest pass is across all objectives, and only landed objectives
  // get checks. A capability that has not landed has no verification of its
  // own: the pass is a landed sibling's, while a never-landed objective
  // holds the capability at planned.
  if (!feature.implemented) {
    return `latest pass by ${newest.by ?? "someone"}; another objective has not landed`;
  }
  // On an Implemented card another landed objective may still hold it back,
  // so it never claims "verified by".
  if (!feature.verified) {
    return `latest pass by ${newest.by ?? "someone"}; another landed objective is not verified`;
  }
  return `verified by ${newest.by ?? "someone"}`;
}

/** The deploy a live claim stands on, and only that. Without an anchor in
 * the evidence (an unshipped mission, or a capability that never landed)
 * `last_deploy` is the newest Spawn deploy of any source, not this
 * capability's: say what the records do support instead of "deployed". */
export function deployNote(feature: Feature, locale: FeatureLocale = "en"): string {
  const deploy = feature.evidence.deploy;
  if (locale === "zh") {
    if (deploy !== null) {
      const head = deploy.head ? deploy.head.slice(0, 12) : "未知版本";
      return deploy.ok
        ? `已部署 ${head}`
        : `部署 ${head} 失败${deploy.reason ? `：${deploy.reason}` : ""}`;
    }
    if (!feature.implemented) return "未部署：尚无任何落地";
    const kinds = new Set(feature.gaps.map((gap) => gap.kind));
    if (kinds.has("live_not_observable")) return "没有部署流水线发布此源码：无法观测是否上线";
    if (kinds.has("not_deployed")) return "未部署：在最近一次成功部署之后才落地";
    if (kinds.has("no_deploy_record")) return "没有部署记录";
    return "尚未部署";
  }
  if (deploy !== null) {
    const head = deploy.head ? deploy.head.slice(0, 12) : "unknown";
    return deploy.ok
      ? `deployed ${head}`
      : `deploy ${head} failed${deploy.reason ? `: ${deploy.reason}` : ""}`;
  }
  if (!feature.implemented) return "not deployed: nothing has landed";
  const gaps = new Set(feature.gaps.map((gap) => gap.kind));
  if (gaps.has("live_not_observable")) {
    return "no deploy ships this source: live is not observable";
  }
  if (gaps.has("not_deployed")) {
    return "not deployed: landed after the newest successful deploy";
  }
  if (gaps.has("no_deploy_record")) return "no deploy record";
  return "not deployed yet";
}

/** Why the map has no backlog objectives, and whether a mapping still
 * supplies capabilities: a readable mapping keeps its capabilities when the
 * backlog directory moves, so the banner must not claim the map is empty. */
export function backlogExplanation(
  mission: FeatureMission,
  locale: FeatureLocale = "en",
): string {
  const backlog = mission.backlog ?? (locale === "zh" ? "目标清单路径" : "path");
  if (locale === "zh") {
    const capabilities =
      mission.mapping.kind === "file" && mission.features.length > 0
        ? "下方能力列表仍由映射文件提供"
        : "因此地图暂无可展示的能力项";
    return `任务 backlog（${backlog}）无法读取：各目标进度未知，${capabilities}`;
  }
  const capabilities =
    mission.mapping.kind === "file" && mission.features.length > 0
      ? "the capabilities below come from its mapping"
      : "so the map has no capabilities to show";
  return `The mission's backlog ${backlog} could not be read: its objectives are unknown, ${capabilities}`;
}

const BACKLOG_MODE_ZH: Record<BacklogMode, { label: string; note: string }> = {
  local: { label: "本地 backlog", note: "从本机 backlog 目录读取目标进度" },
  local_fallback: {
    label: "本地备用 backlog",
    note: "首选 backlog 不可用，已自动改用备用路径",
  },
  control_plane_registry: {
    label: "控制面只读快照",
    note: "本机没有 backlog，展示控制面能力注册表的只读快照",
  },
  error: { label: "backlog 读取失败", note: "backlog 无法读取，目标进度未知" },
  none: { label: "无 backlog", note: "评审或新项目任务：能力来自源仓库 main 上的注册表" },
};

const BACKLOG_MODE_EN: Record<BacklogMode, { label: string; note: string }> = {
  local: { label: "Local backlog", note: "Objective progress read from the local backlog directory" },
  local_fallback: {
    label: "Local fallback backlog",
    note: "The preferred backlog was unavailable; a fallback path is in use",
  },
  control_plane_registry: {
    label: "Control-plane snapshot",
    note: "No local backlog here: a read-only snapshot of the control plane's registry",
  },
  error: { label: "Backlog unreadable", note: "The backlog could not be read: objective progress is unknown" },
  none: { label: "No backlog", note: "A review or new-project mission: capabilities come from its main's registry" },
};

/** Where a mission's backlog came from, in a person's words. */
export function backlogModeLabel(mode: BacklogMode | null, locale: FeatureLocale): string | null {
  if (mode === null) return null;
  return locale === "zh" ? BACKLOG_MODE_ZH[mode].label : BACKLOG_MODE_EN[mode].label;
}

export function backlogModeNote(mode: BacklogMode | null, locale: FeatureLocale): string | null {
  if (mode === null) return null;
  return locale === "zh" ? BACKLOG_MODE_ZH[mode].note : BACKLOG_MODE_EN[mode].note;
}

function shortSha(sha: string | null): string | null {
  return sha ? sha.slice(0, 8) : null;
}

/** The blocker in one line. */
export function blockerText(blocker: FeatureBlocker, locale: FeatureLocale = "en"): string {
  const shortMain = shortSha(blocker.main);
  const shortCurrent = shortSha(blocker.current_main);
  if (locale === "zh") {
    switch (blocker.kind) {
      case "mission_halted":
        return `任务已中止${blocker.reason ? `：${blocker.reason}` : ""}`;
      case "mission_paused":
        return `任务已暂停${blocker.reason ? `：${blocker.reason}` : ""}`;
      case "main_red": {
        const checkLabel = blocker.scenario ? ` ${blocker.scenario} ` : "";
        if (blocker.stale) {
          if (shortMain && shortCurrent) {
            return `旧基线 ${shortMain} 的${checkLabel}检查曾失败（当前已推进至 ${shortCurrent}，等待复测）`;
          }
          if (shortMain) {
            return `旧基线 ${shortMain} 的${checkLabel}检查曾失败（等待复测）`;
          }
          return `历史基线的${checkLabel}检查曾失败（等待复测）`;
        }
        const shaLabel = shortMain ? ` ${shortMain} ` : "";
        const count = blocker.failure_count > 0 ? `（${blocker.failure_count} 项失败）` : "";
        return `主干${shaLabel}检查${checkLabel}失败${count}`;
      }
      case "sent_back":
        return `任务 #${blocker.task ?? "?"} 已退回修改${blocker.reason ? `：${blocker.reason}` : ""}`;
      case "cancelled":
        return `任务 #${blocker.task ?? "?"} 已取消${blocker.reason ? `：${blocker.reason}` : ""}`;
      case "accepted_without_landing":
        return "已在门禁外验收：未合并到主干";
      default:
        return blocker.kind;
    }
  }
  switch (blocker.kind) {
    case "mission_halted":
      return `mission halted${blocker.reason ? `: ${blocker.reason}` : ""}`;
    case "mission_paused":
      return `mission paused${blocker.reason ? `: ${blocker.reason}` : ""}`;
    case "main_red": {
      if (blocker.stale) {
        return `main was red${blocker.scenario ? ` on ${blocker.scenario}` : ""}${shortMain ? ` at ${shortMain}` : ""}${shortCurrent ? ` (now at ${shortCurrent}, awaiting re-check)` : " (awaiting re-check)"}`;
      }
      return `main is red${blocker.scenario ? ` on ${blocker.scenario}` : ""}${shortMain ? ` (${shortMain})` : ""}${blocker.failure_count > 0 ? ` · ${blocker.failure_count} failed` : ""}`;
    }
    case "sent_back":
      return `task #${blocker.task ?? "?"} sent back${blocker.reason ? `: ${blocker.reason}` : ""}`;
    case "cancelled":
      return `task #${blocker.task ?? "?"} cancelled${blocker.reason ? `: ${blocker.reason}` : ""}`;
    case "accepted_without_landing":
      return "accepted outside a gate: it never lands";
    default:
      return blocker.kind;
  }
}

/** The owner, or who last held the work, in one line. */
export function ownerText(owner: FeatureOwner | null): string | null {
  if (owner === null) return null;
  const who = owner.agent_id ?? owner.session_id ?? "unknown agent";
  return `${who} · task #${owner.task ?? "?"} (${owner.state})`;
}
