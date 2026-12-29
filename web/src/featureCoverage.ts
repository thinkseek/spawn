import { apiError, apiHeaders, getAuthEpoch, peekApi, readApi, reportUnauthorizedStatus, sameOriginFetch } from "./api.ts";
import { FEATURE_KINDS, RELATION_KINDS, type FeatureKind, type RelationKind } from "./features.ts";
import {
  isRecord,
  readList as arr,
  readNumber as num,
  readNumRecord as numRecord,
  readObject as obj,
  readOptionalTextAny as optStr,
  readText as str,
  wEnum,
  wList,
  wNum,
  wObj,
  wStr,
} from "./wire.ts";

export type { FeatureKind, RelationKind };

const readExclusionRule = wObj({
  id: "s",
  pattern: "s",
  category: wStr("excluded"),
  reason: "s",
});

const readBoundaryPolicy = wObj({
  project_name: wStr("Spawn"),
  description: "s",
  included_categories: "s[]!",
  exclusions: wList(readExclusionRule),
});

const readFeatureRelation = wObj({
  kind: wEnum(RELATION_KINDS, "relates_to"),
  target: "s",
  note: "s!?",
});

const readProvenance = wObj({
  objectives: "s[]!",
  tasks: "s[]!",
  agents: "s[]!",
  commits: "s[]!",
  tests: "s[]!",
  deploys: "s[]!",
  artifacts: "s[]!",
  discussions: "s[]!",
});

const normalizeFeatureSummary = wObj({
  id: "s",
  title: "s",
  kind: wEnum(FEATURE_KINDS, "capability"),
  parent: "s!?",
  summary: "s",
  status_note: "s!?",
  file_count: "n",
  relations: wList(readFeatureRelation),
  provenance: readProvenance,
});
export type CoverageFeatureSummary = ReturnType<typeof normalizeFeatureSummary>;

const readScanCounts = wObj({
  total_seen: "n",
  in_scope: "n",
  covered: "n",
  unassociated_wild: "n",
  stale_references: "n",
  explicit_exclusions: "n",
  multi_feature_files: "n",
  orphan_features: "n",
  invalid_relations: "n",
});

const readWildFile = wObj({
  path: "s",
  tracked: "b",
  size_bytes: "n",
  reason: "s",
  evidence: "s[]!",
  suggested_features: "s[]!",
});
export type WildFileFinding = ReturnType<typeof readWildFile>;

const readStaleRef = wObj({
  path: "s",
  referencing_features: "s[]!",
  rename_candidates: "s[]!",
});

const readExcludedFile = wObj({ path: "s", rule_id: "s", category: "s", reason: "s" });

const readBidirectionalIndex = wObj({ feature_to_files: "rec<s[]>", file_to_features: "rec<s[]>" });

const readConsistency = wObj({
  orphan_features: "s[]!",
  dangling_relations: "s[]!",
  self_links: "s[]!",
  cycle_errors: "s[]!",
  duplicate_feature_ids: "s[]!",
  invalid_paths: "s[]!",
});
export type ConsistencyReport = ReturnType<typeof readConsistency>;

export const normalizeScanReport = wObj({
  schema_version: wNum(1),
  scanned_at_ms: "n",
  initiative_id: wStr("t559u"),
  boundary: readBoundaryPolicy,
  counts: readScanCounts,
  unassociated_files: wList(readWildFile),
  stale_references: wList(readStaleRef),
  excluded_files: wList(readExcludedFile),
  bidirectional_index: readBidirectionalIndex,
  consistency: readConsistency,
});
export type ScanReport = ReturnType<typeof normalizeScanReport>;

const readUpdateFields = wObj({
  path: "s",
  added_to_features: "s[]!",
  already_associated_features: "s[]!",
  all_associated_features: "s[]!",
});
export type AssociationUpdate = ReturnType<typeof readUpdateFields>;

const normalizeUpdate = (value: unknown): AssociationUpdate | null =>
  isRecord(value) && str(value.path) ? readUpdateFields(value) : null;

export function normalizeFeatureCoverage(value: unknown) {
  const r = obj(value);
  return {
    root: str(r.root),
    registry_path: str(r.registry_path),
    registry_writable: r.registry_writable !== false,
    read_only_reason: r.registry_writable === false ? optStr(r.read_only_reason) : null,
    report: normalizeScanReport(r.report),
    features: arr(r.features).map(normalizeFeatureSummary),
    update: normalizeUpdate(r.update),
  };
}
export type FeatureCoverageResponse = ReturnType<typeof normalizeFeatureCoverage>;

export function parseFeatureCoverageResponse(value: unknown): FeatureCoverageResponse {
  if (!isRecord(value)) throw new Error("Invalid coverage response: expected a JSON object");
  if (!isRecord(value.report)) throw new Error("Invalid coverage response: missing report object");
  if (!Array.isArray(value.features)) {
    throw new Error("Invalid coverage response: missing features array");
  }
  const report = value.report;
  if (!isRecord(report.counts)) throw new Error("Invalid coverage response: missing report.counts");
  for (const key of [
    "total_seen",
    "in_scope",
    "covered",
    "unassociated_wild",
    "stale_references",
    "explicit_exclusions",
  ]) {
    const m = report.counts[key];
    if (typeof m !== "number" || !Number.isFinite(m)) {
      throw new Error(`Invalid coverage response: missing numeric report.counts.${key}`);
    }
  }
  if (
    !isRecord(report.boundary) ||
    !isRecord(report.consistency) ||
    !isRecord(report.bidirectional_index) ||
    !Array.isArray(report.unassociated_files) ||
    !Array.isArray(report.stale_references) ||
    !Array.isArray(report.excluded_files)
  ) {
    throw new Error("Invalid coverage response: incomplete report payload");
  }
  return normalizeFeatureCoverage(value);
}

export interface HttpJsonResponseLike {
  ok: boolean;
  status: number;
  json(): Promise<unknown>;
}

export async function parseCoverageHttpResponse(
  response: HttpJsonResponseLike,
  makeError: (status: number, detail: string) => Error,
): Promise<FeatureCoverageResponse> {
  if (!response.ok) {
    let detail = "";
    try {
      const payload = await response.json();
      if (isRegistryReadOnlyRefusal(response.status, payload)) {
        detail = str(payload.error) || str(payload.read_only_reason) || DEFAULT_READ_ONLY_REASON;
      } else if (isRecord(payload) && typeof payload.error === "string") {
        detail = payload.error;
      }
    } catch {
      /* non-JSON error body */
    }
    throw makeError(response.status, detail);
  }
  let payload: unknown;
  try {
    payload = await response.json();
  } catch {
    throw makeError(
      response.status,
      "server returned a non-JSON body where a coverage scan JSON payload was expected",
    );
  }
  return parseFeatureCoverageResponse(payload);
}

export const fetchCoverageProjects = (signal: AbortSignal): Promise<CoverageProject[]> =>
  readApi("/api/features/coverage/projects", signal, normalizeCoverageProjects);
export const fetchFeatureCoverage = (
  signal: AbortSignal,
  mission: number | null = null,
): Promise<FeatureCoverageResponse> =>
  readApi(coverageUrl("/api/features/coverage", mission), signal, parseFeatureCoverageResponse);
export const fetchFeatureTruth = (
  signal: AbortSignal,
  mission: number | null = null,
  project: string | null = null,
): Promise<FeatureTruthResponse> =>
  readApi(truthUrl({ mission, project }), signal, parseFeatureTruthResponse);
export const peekFeatureTruth = (mission: number | null): FeatureTruthResponse | null =>
  peekApi(truthUrl({ mission }), parseFeatureTruthResponse);

async function postCoverage(
  path: string,
  body: unknown,
  signal?: AbortSignal,
  mission: number | null = null,
): Promise<FeatureCoverageResponse> {
  const ep = getAuthEpoch();
  const response = await sameOriginFetch(coverageUrl(path, mission), {
    method: "POST",
    signal,
    cache: "no-store",
    headers: { ...apiHeaders(), "Content-Type": "application/json" },
    body: JSON.stringify(body),
  });
  if (!signal?.aborted && getAuthEpoch() === ep) reportUnauthorizedStatus(response.status);
  return parseCoverageHttpResponse(response, (status, detail) => apiError(status, detail, "write"));
}

export const runWildFileScan = (
  signal?: AbortSignal,
  mission: number | null = null,
): Promise<FeatureCoverageResponse> => postCoverage("/api/features/scan", {}, signal, mission);
export const associateWildFile = (
  path: string,
  features: string[],
  signal?: AbortSignal,
  mission: number | null = null,
): Promise<FeatureCoverageResponse> =>
  postCoverage("/api/features/associate", { path, features }, signal, mission);

export const initialWildFileSelection = (_finding?: WildFileFinding): string[] => [];
export const toggleWildFileSelection = (selected: readonly string[], featureId: string): string[] =>
  selected.includes(featureId) ? selected.filter((i) => i !== featureId) : [...selected, featureId];
export const canSubmitWildFileAssociation = (
  selected: readonly string[],
  saving = false,
  registryWritable = true,
): boolean => registryWritable && selected.length > 0 && !saving;

export const REGISTRY_READ_ONLY_CODE = "registry_read_only";
const DEFAULT_READ_ONLY_REASON =
  "The feature registry on this server is read-only, so associations cannot be saved here.";

export const registryReadOnlyNotice = (
  data: Pick<FeatureCoverageResponse, "registry_writable" | "read_only_reason">,
): string | null =>
  data.registry_writable ? null : data.read_only_reason?.trim() || DEFAULT_READ_ONLY_REASON;

export const isRegistryReadOnlyRefusal = (
  status: number,
  payload: unknown,
): payload is Record<string, unknown> =>
  status === 409 && isRecord(payload) && payload.code === REGISTRY_READ_ONLY_CODE;

export const consistencyIssueCount = (c: ConsistencyReport): number =>
  c.orphan_features.length +
  c.dangling_relations.length +
  c.self_links.length +
  c.cycle_errors.length +
  c.duplicate_feature_ids.length +
  c.invalid_paths.length;

export const isScanClean = (r: ScanReport): boolean =>
  r.unassociated_files.length === 0 &&
  r.stale_references.length === 0 &&
  consistencyIssueCount(r.consistency) === 0;

export function accountingIdentitiesHold(report: ScanReport): boolean {
  const c = report.counts;
  if (
    c.covered + c.unassociated_wild !== c.in_scope ||
    c.in_scope + c.explicit_exclusions !== c.total_seen ||
    report.unassociated_files.length !== c.unassociated_wild ||
    report.stale_references.length !== c.stale_references ||
    report.excluded_files.length !== c.explicit_exclusions ||
    Object.keys(report.bidirectional_index.file_to_features).length !== c.covered
  ) {
    return false;
  }
  const wildSet = new Set(report.unassociated_files.map((i) => i.path));
  return report.excluded_files.every(
    (ex) => !wildSet.has(ex.path) && !Object.hasOwn(report.bidirectional_index.file_to_features, ex.path),
  );
}

export const fileAssociatedFeatures = (r: ScanReport, path: string): string[] =>
  Object.hasOwn(r.bidirectional_index.file_to_features, path) ? r.bidirectional_index.file_to_features[path] : [];
export const featureAssociatedFiles = (r: ScanReport, featureId: string): string[] =>
  Object.hasOwn(r.bidirectional_index.feature_to_files, featureId) ? r.bidirectional_index.feature_to_files[featureId] : [];

export const coverageUrl = (path: string, mission: number | null): string =>
  mission === null ? path : `${path}?mission=${encodeURIComponent(String(mission))}`;

export interface CoverageProject {
  mission: number;
  label: string;
  registry: string;
}

export function normalizeCoverageProjects(value: unknown): CoverageProject[] {
  return arr(obj(value).projects).flatMap((entry): CoverageProject[] => {
    const p = obj(entry);
    const mission = p.mission;
    const registry = p.registry_path;
    if (
      typeof mission !== "number" ||
      !Number.isInteger(mission) ||
      typeof registry !== "string" ||
      !registry
    ) {
      return [];
    }
    const title = (typeof p.text === "string" ? p.text : "").split("\n")[0]?.trim() ?? "";
    const short = title.length > 48 ? `${title.slice(0, 47)}…` : title;
    return [
      {
        mission,
        label: short ? `Mission #${mission} — ${short}` : `Mission #${mission}`,
        registry,
      },
    ];
  });
}

export interface CoverageScope {
  mission: number | null;
  epoch: number;
}
export const INITIAL_COVERAGE_SCOPE: CoverageScope = { mission: null, epoch: 0 };
export const nextCoverageScope = (
  current: CoverageScope,
  mission: number | null,
): CoverageScope => ({ mission, epoch: current.epoch + 1 });
export const isCurrentCoverageScope = (started: CoverageScope, current: CoverageScope): boolean =>
  started.epoch === current.epoch && started.mission === current.mission;

const TRUTH_SEVERITIES = ["error", "warn", "info"] as const;
export type TruthSeverity = (typeof TRUTH_SEVERITIES)[number];

const readTruthEvidenceEdge = wObj({
  from: "s",
  to: "s",
  kind: "s",
  scope: wStr("prod"),
  line: "n",
  via: "s!?",
  precision: wStr("item"),
});

const readSuppressedPair = wObj({
  from_any_of: "s[]!",
  to_any_of: "s[]!",
  reason: "s",
  prod_edges: "n",
});
export type TruthSuppressedPair = ReturnType<typeof readSuppressedPair>;

export interface TruthSuppressed {
  total: number;
  file_edges: number;
  pairs: TruthSuppressedPair[];
}

const readTruthFindingCore = wObj({
  code: wStr("unknown"),
  severity: wEnum(TRUTH_SEVERITIES, "info"),
  waived: "b",
  from_any_of: "s[]!",
  to_any_of: "s[]!",
  features: "s[]!",
  evidence: wList(readTruthEvidenceEdge),
  fix: "s",
});

function normalizeTruthFinding(value: unknown) {
  const r = obj(value);
  const core = readTruthFindingCore(r);
  const suppressed: TruthSuppressed | null = isRecord(r.suppressed)
    ? (() => {
        const pairs = arr(r.suppressed.pairs).map(readSuppressedPair);
        return {
          total: num(r.suppressed.total, pairs.length),
          file_edges: num(r.suppressed.file_edges),
          pairs,
        };
      })()
    : null;
  return {
    ...core,
    evidence_total: num(r.evidence_total, core.evidence.length),
    suppressed,
  };
}
export type TruthFinding = ReturnType<typeof normalizeTruthFinding>;

const readPurityFinding = wObj({
  code: wStr("unknown"),
  severity: wEnum(TRUTH_SEVERITIES, "info"),
  feature_id: "s",
  detail: "s",
  sample_paths: "s[]!",
  fix: "s",
});
export type PurityFinding = ReturnType<typeof readPurityFinding>;

export interface PurityCounts {
  error: number;
  warn: number;
  by_code: Record<string, number>;
}
export interface PurityReport {
  schema_version: number;
  clean: boolean;
  counts: PurityCounts;
  findings: PurityFinding[];
}

const readTruthProjection = wObj({
  file_edges: "n",
  structural: "n",
  unowned: "n",
  internal: "n",
  hierarchy: "n",
  declared: "n",
  implied: "n",
  undeclared: "n",
});

const readTruthGraph = wObj({ units: "n", files: "n", edges: "n", diagnostics: "n" });

const ENFORCED_TRUTH_CODES = new Set([
  "under_declared",
  "ghost",
  "inverted",
  "basis_without_note",
  "kernel_leak",
]);
export const isEnforcedTruthFinding = (f: TruthFinding): boolean =>
  !f.waived && f.severity === "error" && ENFORCED_TRUTH_CODES.has(f.code);

function normalizeTruthCounts(value: unknown, findings: readonly TruthFinding[]) {
  const r = obj(value);
  const by_code = numRecord(r.by_code);
  const cc = (code: string) =>
    typeof r[code] === "number" && Number.isFinite(r[code])
      ? (r[code] as number)
      : Object.hasOwn(by_code, code)
        ? by_code[code]
        : findings.filter((i) => i.code === code).length;
  return {
    error: num(r.error),
    warn: num(r.warn),
    info: num(r.info),
    waived: num(r.waived),
    enforced_violations: num(r.enforced_violations, findings.filter(isEnforcedTruthFinding).length),
    under_declared: cc("under_declared"),
    implied_only: cc("implied_only"),
    test_only_undeclared: cc("test_only_undeclared"),
    ghost: cc("ghost"),
    inverted: cc("inverted"),
    unverifiable: cc("unverifiable"),
    static_cycle: cc("static_cycle"),
    basis_without_note: cc("basis_without_note"),
    kernel_leak: cc("kernel_leak"),
    entrypoint_imported: cc("entrypoint_imported"),
    waiver_unused: cc("waiver_unused"),
    by_code,
  };
}

const readTruthHeader = wObj({
  schema_version: wNum(1),
  project: wStr("Spawn"),
  root: "s",
  registry_path: "s",
  git_head: "s!?",
  today: "s",
  projection: readTruthProjection,
  graph: readTruthGraph,
});

export function normalizeFeatureTruth(value: unknown) {
  const r = obj(value);
  const findings = arr(r.findings).map(normalizeTruthFinding);
  const pur = obj(r.purity);
  const purCounts = obj(pur.counts);
  const purErr = num(purCounts.error);
  return {
    ...readTruthHeader(r),
    counts: normalizeTruthCounts(r.counts, findings),
    enforced_violations: Array.isArray(r.enforced_violations)
      ? arr(r.enforced_violations).map(normalizeTruthFinding)
      : findings.filter(isEnforcedTruthFinding),
    findings,
    purity: {
      schema_version: num(pur.schema_version, 1),
      clean: typeof pur.clean === "boolean" ? pur.clean : purErr === 0,
      counts: { error: purErr, warn: num(purCounts.warn), by_code: numRecord(purCounts.by_code) },
      findings: arr(pur.findings).map(readPurityFinding),
    } as PurityReport,
  };
}
export type FeatureTruthResponse = ReturnType<typeof normalizeFeatureTruth>;

export type TruthVerdict =
  | { kind: "violations"; count: number }
  | { kind: "warnings"; count: number }
  | { kind: "unchecked" }
  | { kind: "match" };

export function truthVerdict(truth: FeatureTruthResponse): TruthVerdict {
  if (truth.counts.enforced_violations > 0) {
    return { kind: "violations", count: truth.counts.enforced_violations };
  }
  if (truth.counts.warn > 0) return { kind: "warnings", count: truth.counts.warn };
  return truth.graph.units === 0 ? { kind: "unchecked" } : { kind: "match" };
}

export function truthUrl(
  options: { mission?: number | null; project?: string | null } = {},
): string {
  if (typeof options.mission === "number" && Number.isInteger(options.mission)) {
    return `/api/features/truth?mission=${encodeURIComponent(String(options.mission))}`;
  }
  const project = options.project?.trim() ?? "";
  return project
    ? `/api/features/truth?project=${encodeURIComponent(project)}`
    : "/api/features/truth";
}

export function parseFeatureTruthResponse(value: unknown): FeatureTruthResponse {
  if (!isRecord(value)) throw new Error("Invalid truth response: expected a JSON object");
  if (typeof value.schema_version !== "number" || !Number.isFinite(value.schema_version)) {
    throw new Error("Invalid truth response: missing numeric schema_version");
  }
  if (!isRecord(value.counts)) throw new Error("Invalid truth response: missing counts object");
  if (!Array.isArray(value.findings)) {
    throw new Error("Invalid truth response: missing findings array");
  }
  if (!isRecord(value.purity) || !isRecord(value.purity.counts)) {
    throw new Error("Invalid truth response: missing purity object");
  }
  if (!Array.isArray(value.purity.findings)) {
    throw new Error("Invalid truth response: missing purity.findings array");
  }
  return normalizeFeatureTruth(value);
}

export interface TruthFindingFilter {
  code?: string;
  severity?: "all" | TruthSeverity;
  includeWaived?: boolean;
  query?: string;
}

function matchFindingFilter<T extends { code: string; severity: TruthSeverity }>(
  findings: readonly T[],
  filter: { code?: string; severity?: "all" | TruthSeverity; query?: string },
  skip: (f: T) => boolean,
  haystack: (f: T) => string[],
): T[] {
  const code = filter.code && filter.code !== "all" ? filter.code : null;
  const severity = filter.severity && filter.severity !== "all" ? filter.severity : null;
  const needle = filter.query?.trim().toLowerCase() ?? "";
  return findings.filter((f) => {
    if (skip(f) || (code && f.code !== code) || (severity && f.severity !== severity)) return false;
    return !needle || haystack(f).some((s) => s.toLowerCase().includes(needle));
  });
}

export const filterTruthFindings = (
  findings: readonly TruthFinding[],
  filter: TruthFindingFilter,
): TruthFinding[] =>
  matchFindingFilter(
    findings,
    filter,
    (f) => filter.includeWaived === false && f.waived,
    (f) => [
      f.code,
      f.fix,
      ...f.from_any_of,
      ...f.to_any_of,
      ...f.features,
      ...f.evidence.flatMap((e) => [e.from, e.to, e.via ?? ""]),
    ],
  );

export const filterPurityFindings = (
  findings: readonly PurityFinding[],
  filter: { code?: string; severity?: "all" | TruthSeverity; query?: string },
): PurityFinding[] =>
  matchFindingFilter(
    findings,
    filter,
    () => false,
    (f) => [f.code, f.feature_id, f.detail, f.fix, ...f.sample_paths],
  );

export interface FeatureTruthNodeSummary {
  status: "clean" | "warn" | "error";
  truthErrors: number;
  truthWarnings: number;
  truthInfo: number;
  enforcedViolations: number;
  purityErrors: number;
  purityWarnings: number;
  truthFindings: TruthFinding[];
  purityFindings: PurityFinding[];
}

export function featureTruthSummaryFor(
  truth: FeatureTruthResponse | null | undefined,
  featureId: string,
): FeatureTruthNodeSummary | null {
  if (!truth || !featureId || truthVerdict(truth).kind === "unchecked") return null;
  const truthFindings = truth.findings.filter(
    (f) =>
      f.from_any_of.includes(featureId) ||
      f.to_any_of.includes(featureId) ||
      f.features.includes(featureId),
  );
  const purityFindings = truth.purity.findings.filter((f) => f.feature_id === featureId);
  let truthErrors = 0;
  let truthWarnings = 0;
  let truthInfo = 0;
  let enforcedViolations = 0;
  for (const f of truthFindings) {
    if (f.waived) continue;
    if (isEnforcedTruthFinding(f)) enforcedViolations += 1;
    if (f.severity === "error") truthErrors += 1;
    else if (f.severity === "warn") truthWarnings += 1;
    else truthInfo += 1;
  }
  const purityErrors = purityFindings.filter((f) => f.severity === "error").length;
  const purityWarnings = purityFindings.length - purityErrors;
  const status =
    truthErrors + purityErrors > 0
      ? "error"
      : truthWarnings + purityWarnings > 0
        ? "warn"
        : "clean";
  return {
    status,
    truthErrors,
    truthWarnings,
    truthInfo,
    enforcedViolations,
    purityErrors,
    purityWarnings,
    truthFindings,
    purityFindings,
  };
}

const TRUTH_CODE_LABELS: Record<string, string> = {
  under_declared: "Under-declared",
  implied_only: "Implied only",
  test_only_undeclared: "Test-only undeclared",
  ghost: "Ghost",
  inverted: "Inverted",
  unverifiable: "Unverifiable",
  static_cycle: "Static cycle",
  basis_without_note: "Basis without note",
  kernel_leak: "Kernel leak",
  entrypoint_imported: "Entrypoint imported",
  waiver_unused: "Waiver unused",
};
const PURITY_CODE_LABELS: Record<string, string> = {
  domain_direct_files: "Domain direct files",
  glob_catch_all: "Glob catch-all",
  catch_all_bucket: "Catch-all bucket",
  unrelated_directory_span: "Unrelated directory span",
};

export const truthCodeLabel = (code: string): string =>
  Object.hasOwn(TRUTH_CODE_LABELS, code) ? TRUTH_CODE_LABELS[code] : code;
export const purityCodeLabel = (code: string): string =>
  Object.hasOwn(PURITY_CODE_LABELS, code) ? PURITY_CODE_LABELS[code] : code;
