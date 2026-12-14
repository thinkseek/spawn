import {
  isRecord,
  readObject as obj,
  readList as arr,
  readText as str,
  readOptionalTextAny as optStr,
  readNumber as num,
} from "./wire.ts";

export type FeatureKind =
  | "domain"
  | "capability"
  | "initiative"
  | "slice"
  | "research-initiative"
  | "subsystem";
export type RelationKind =
  | "depends_on"
  | "blocks"
  | "implements"
  | "extends"
  | "relates_to"
  | "supersedes"
  | "verifies"
  | "documented_by"
  | "contains";

export interface ExclusionRule {
  id: string;
  pattern: string;
  category: string;
  reason: string;
}

export interface BoundaryPolicy {
  project_name: string;
  description: string;
  included_categories: string[];
  exclusions: ExclusionRule[];
}

export interface FeatureRelation {
  kind: RelationKind;
  target: string;
  note: string | null;
}

export interface FeatureProvenance {
  objectives: string[];
  tasks: string[];
  agents: string[];
  commits: string[];
  tests: string[];
  deploys: string[];
  artifacts: string[];
  discussions: string[];
}

export interface CoverageFeatureSummary {
  id: string;
  title: string;
  kind: FeatureKind;
  parent: string | null;
  summary: string;
  status_note: string | null;
  file_count: number;
  relations: FeatureRelation[];
  provenance: FeatureProvenance;
}

export interface ScanCounts {
  total_seen: number;
  in_scope: number;
  covered: number;
  unassociated_wild: number;
  stale_references: number;
  explicit_exclusions: number;
  multi_feature_files: number;
  orphan_features: number;
  invalid_relations: number;
}

export interface WildFileFinding {
  path: string;
  tracked: boolean;
  size_bytes: number;
  reason: string;
  evidence: string[];
  suggested_features: string[];
}

export interface StaleFileReference {
  path: string;
  referencing_features: string[];
  rename_candidates: string[];
}

export interface ExcludedFileEntry {
  path: string;
  rule_id: string;
  category: string;
  reason: string;
}

export interface BidirectionalIndex {
  feature_to_files: Record<string, string[]>;
  file_to_features: Record<string, string[]>;
}

export interface ConsistencyReport {
  orphan_features: string[];
  dangling_relations: string[];
  self_links: string[];
  cycle_errors: string[];
  duplicate_feature_ids: string[];
  invalid_paths: string[];
}

export interface ScanReport {
  schema_version: number;
  scanned_at_ms: number;
  initiative_id: string;
  boundary: BoundaryPolicy;
  counts: ScanCounts;
  unassociated_files: WildFileFinding[];
  stale_references: StaleFileReference[];
  excluded_files: ExcludedFileEntry[];
  bidirectional_index: BidirectionalIndex;
  consistency: ConsistencyReport;
}

export interface AssociationUpdate {
  path: string;
  added_to_features: string[];
  already_associated_features: string[];
  all_associated_features: string[];
}

export interface FeatureCoverageResponse {
  root: string;
  registry_path: string;
  registry_writable: boolean;
  read_only_reason: string | null;
  report: ScanReport;
  features: CoverageFeatureSummary[];
  update: AssociationUpdate | null;
}

const strList = (v: unknown): string[] => arr(v).filter((e): e is string => typeof e === "string");

function strRecord(v: unknown): Record<string, string[]> {
  const out: Record<string, string[]> = {};
  for (const [k, val] of Object.entries(obj(v))) out[k] = strList(val);
  return out;
}

const FEATURE_KINDS = new Set<FeatureKind>([
  "domain",
  "capability",
  "initiative",
  "slice",
  "research-initiative",
  "subsystem",
]);
const RELATION_KINDS = new Set<RelationKind>([
  "depends_on",
  "blocks",
  "implements",
  "extends",
  "relates_to",
  "supersedes",
  "verifies",
  "documented_by",
  "contains",
]);

const featureKind = (v: unknown): FeatureKind =>
  typeof v === "string" && FEATURE_KINDS.has(v as FeatureKind) ? (v as FeatureKind) : "capability";

const relationKind = (v: unknown): RelationKind =>
  typeof v === "string" && RELATION_KINDS.has(v as RelationKind)
    ? (v as RelationKind)
    : "relates_to";

export function normalizeScanReport(value: unknown): ScanReport {
  const raw = obj(value);
  const b = obj(raw.boundary);
  const c = obj(raw.counts);
  const bi = obj(raw.bidirectional_index);
  const cs = obj(raw.consistency);
  return {
    schema_version: num(raw.schema_version, 1),
    scanned_at_ms: num(raw.scanned_at_ms),
    initiative_id: str(raw.initiative_id, "t559u"),
    boundary: {
      project_name: str(b.project_name, "Spawn"),
      description: str(b.description),
      included_categories: strList(b.included_categories),
      exclusions: arr(b.exclusions).map((e) => {
        const r = obj(e);
        return {
          id: str(r.id),
          pattern: str(r.pattern),
          category: str(r.category, "excluded"),
          reason: str(r.reason),
        };
      }),
    },
    counts: {
      total_seen: num(c.total_seen),
      in_scope: num(c.in_scope),
      covered: num(c.covered),
      unassociated_wild: num(c.unassociated_wild),
      stale_references: num(c.stale_references),
      explicit_exclusions: num(c.explicit_exclusions),
      multi_feature_files: num(c.multi_feature_files),
      orphan_features: num(c.orphan_features),
      invalid_relations: num(c.invalid_relations),
    },
    unassociated_files: arr(raw.unassociated_files).map((e) => {
      const i = obj(e);
      return {
        path: str(i.path),
        tracked: i.tracked === true,
        size_bytes: num(i.size_bytes),
        reason: str(i.reason),
        evidence: strList(i.evidence),
        suggested_features: strList(i.suggested_features),
      };
    }),
    stale_references: arr(raw.stale_references).map((e) => {
      const i = obj(e);
      return {
        path: str(i.path),
        referencing_features: strList(i.referencing_features),
        rename_candidates: strList(i.rename_candidates),
      };
    }),
    excluded_files: arr(raw.excluded_files).map((e) => {
      const i = obj(e);
      return {
        path: str(i.path),
        rule_id: str(i.rule_id),
        category: str(i.category),
        reason: str(i.reason),
      };
    }),
    bidirectional_index: {
      feature_to_files: strRecord(bi.feature_to_files),
      file_to_features: strRecord(bi.file_to_features),
    },
    consistency: {
      orphan_features: strList(cs.orphan_features),
      dangling_relations: strList(cs.dangling_relations),
      self_links: strList(cs.self_links),
      cycle_errors: strList(cs.cycle_errors),
      duplicate_feature_ids: strList(cs.duplicate_feature_ids),
      invalid_paths: strList(cs.invalid_paths),
    },
  };
}

function normalizeFeatureSummary(value: unknown): CoverageFeatureSummary {
  const r = obj(value);
  const p = obj(r.provenance);
  return {
    id: str(r.id),
    title: str(r.title),
    kind: featureKind(r.kind),
    parent: optStr(r.parent),
    summary: str(r.summary),
    status_note: optStr(r.status_note),
    file_count: num(r.file_count),
    relations: arr(r.relations).map((e) => {
      const rel = obj(e);
      return { kind: relationKind(rel.kind), target: str(rel.target), note: optStr(rel.note) };
    }),
    provenance: {
      objectives: strList(p.objectives),
      tasks: strList(p.tasks),
      agents: strList(p.agents),
      commits: strList(p.commits),
      tests: strList(p.tests),
      deploys: strList(p.deploys),
      artifacts: strList(p.artifacts),
      discussions: strList(p.discussions),
    },
  };
}

function normalizeUpdate(value: unknown): AssociationUpdate | null {
  if (!isRecord(value)) return null;
  const path = str(value.path);
  return path
    ? {
        path,
        added_to_features: strList(value.added_to_features),
        already_associated_features: strList(value.already_associated_features),
        all_associated_features: strList(value.all_associated_features),
      }
    : null;
}

export function normalizeFeatureCoverage(value: unknown): FeatureCoverageResponse {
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

export function parseFeatureCoverageResponse(value: unknown): FeatureCoverageResponse {
  if (!isRecord(value)) throw new Error("Invalid coverage response: expected a JSON object");
  if (!isRecord(value.report)) throw new Error("Invalid coverage response: missing report object");
  if (!Array.isArray(value.features))
    throw new Error("Invalid coverage response: missing features array");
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

export const initialWildFileSelection = (_finding?: WildFileFinding): string[] => [];

export const toggleWildFileSelection = (
  selected: readonly string[],
  featureId: string,
): string[] =>
  selected.includes(featureId) ? selected.filter((i) => i !== featureId) : [...selected, featureId];

export const canSubmitWildFileAssociation = (
  selected: readonly string[],
  saving = false,
  registryWritable = true,
): boolean => registryWritable && selected.length > 0 && !saving;

export const REGISTRY_READ_ONLY_CODE = "registry_read_only";
const DEFAULT_READ_ONLY_REASON =
  "The feature registry on this server is read-only, so associations cannot be saved here.";

export function registryReadOnlyNotice(
  data: Pick<FeatureCoverageResponse, "registry_writable" | "read_only_reason">,
): string | null {
  if (data.registry_writable) return null;
  return data.read_only_reason?.trim() || DEFAULT_READ_ONLY_REASON;
}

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
    (ex) => !wildSet.has(ex.path) && !(ex.path in report.bidirectional_index.file_to_features),
  );
}

export const fileAssociatedFeatures = (r: ScanReport, path: string): string[] =>
  r.bidirectional_index.file_to_features[path] ?? [];

export const featureAssociatedFiles = (r: ScanReport, featureId: string): string[] =>
  r.bidirectional_index.feature_to_files[featureId] ?? [];

export function formatBytes(bytes: number): string {
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KiB`;
  return `${(bytes / (1024 * 1024)).toFixed(1)} MiB`;
}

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
    )
      return [];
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
): CoverageScope => ({
  mission,
  epoch: current.epoch + 1,
});
export const isCurrentCoverageScope = (started: CoverageScope, current: CoverageScope): boolean =>
  started.epoch === current.epoch && started.mission === current.mission;

export type TruthSeverity = "error" | "warn" | "info";

export interface TruthEvidenceEdge {
  from: string;
  to: string;
  kind: string;
  scope: string;
  line: number;
  via: string | null;
  precision: string;
}

export interface TruthSuppressedPair {
  from_any_of: string[];
  to_any_of: string[];
  reason: string;
  prod_edges: number;
}

export interface TruthSuppressed {
  total: number;
  file_edges: number;
  pairs: TruthSuppressedPair[];
}

export interface TruthFinding {
  code: string;
  severity: TruthSeverity;
  waived: boolean;
  from_any_of: string[];
  to_any_of: string[];
  features: string[];
  evidence_total: number;
  evidence: TruthEvidenceEdge[];
  fix: string;
  suppressed: TruthSuppressed | null;
}

export interface TruthCounts {
  error: number;
  warn: number;
  info: number;
  waived: number;
  enforced_violations: number;
  under_declared: number;
  implied_only: number;
  test_only_undeclared: number;
  ghost: number;
  inverted: number;
  unverifiable: number;
  static_cycle: number;
  basis_without_note: number;
  kernel_leak: number;
  entrypoint_imported: number;
  waiver_unused: number;
  by_code: Record<string, number>;
}

export interface PurityFinding {
  code: string;
  severity: TruthSeverity;
  feature_id: string;
  detail: string;
  sample_paths: string[];
  fix: string;
}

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

export interface TruthProjectionSummary {
  file_edges: number;
  structural: number;
  unowned: number;
  internal: number;
  hierarchy: number;
  declared: number;
  implied: number;
  undeclared: number;
}

export interface TruthGraphSummary {
  units: number;
  files: number;
  edges: number;
  diagnostics: number;
}

export interface FeatureTruthResponse {
  schema_version: number;
  project: string;
  root: string;
  registry_path: string;
  git_head: string | null;
  today: string;
  projection: TruthProjectionSummary;
  counts: TruthCounts;
  enforced_violations: TruthFinding[];
  findings: TruthFinding[];
  purity: PurityReport;
  graph: TruthGraphSummary;
}

const ENFORCED_TRUTH_CODES = new Set([
  "under_declared",
  "ghost",
  "inverted",
  "basis_without_note",
  "kernel_leak",
]);

export const isEnforcedTruthFinding = (f: TruthFinding): boolean =>
  !f.waived && f.severity === "error" && ENFORCED_TRUTH_CODES.has(f.code);

export type TruthVerdict =
  | { kind: "violations"; count: number }
  | { kind: "warnings"; count: number }
  | { kind: "unchecked" }
  | { kind: "match" };

export function truthVerdict(truth: FeatureTruthResponse): TruthVerdict {
  if (truth.counts.enforced_violations > 0)
    return { kind: "violations", count: truth.counts.enforced_violations };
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

const truthSeverity = (v: unknown): TruthSeverity =>
  v === "error" || v === "warn" || v === "info" ? v : "info";

function numRecord(v: unknown): Record<string, number> {
  const out: Record<string, number> = {};
  for (const [k, val] of Object.entries(obj(v))) {
    if (typeof val === "number" && Number.isFinite(val)) out[k] = val;
  }
  return out;
}

function normalizeTruthFinding(value: unknown): TruthFinding {
  const r = obj(value);
  const evidence = arr(r.evidence).map((e) => {
    const d = obj(e);
    return {
      from: str(d.from),
      to: str(d.to),
      kind: str(d.kind),
      scope: str(d.scope, "prod"),
      line: num(d.line),
      via: optStr(d.via),
      precision: str(d.precision, "item"),
    };
  });
  const sup = isRecord(r.suppressed)
    ? (() => {
        const pairs = arr(r.suppressed.pairs).map((e) => {
          const p = obj(e);
          return {
            from_any_of: strList(p.from_any_of),
            to_any_of: strList(p.to_any_of),
            reason: str(p.reason),
            prod_edges: num(p.prod_edges),
          };
        });
        return {
          total: num(r.suppressed.total, pairs.length),
          file_edges: num(r.suppressed.file_edges),
          pairs,
        };
      })()
    : null;
  return {
    code: str(r.code, "unknown"),
    severity: truthSeverity(r.severity),
    waived: r.waived === true,
    from_any_of: strList(r.from_any_of),
    to_any_of: strList(r.to_any_of),
    features: strList(r.features),
    evidence_total: num(r.evidence_total, evidence.length),
    evidence,
    fix: str(r.fix),
    suppressed: sup,
  };
}

function normalizeTruthCounts(value: unknown, findings: readonly TruthFinding[]): TruthCounts {
  const r = obj(value);
  const by_code = numRecord(r.by_code);
  const cc = (code: string) =>
    typeof r[code] === "number" && Number.isFinite(r[code])
      ? (r[code] as number)
      : code in by_code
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

export function normalizeFeatureTruth(value: unknown): FeatureTruthResponse {
  const r = obj(value);
  const findings = arr(r.findings).map(normalizeTruthFinding);
  const p = obj(r.projection);
  const g = obj(r.graph);
  const pur = obj(r.purity);
  const purCounts = obj(pur.counts);
  const purFindings = arr(pur.findings).map((e): PurityFinding => {
    const i = obj(e);
    return {
      code: str(i.code, "unknown"),
      severity: truthSeverity(i.severity),
      feature_id: str(i.feature_id),
      detail: str(i.detail),
      sample_paths: strList(i.sample_paths),
      fix: str(i.fix),
    };
  });
  const purErr = num(purCounts.error);
  return {
    schema_version: num(r.schema_version, 1),
    project: str(r.project, "Spawn"),
    root: str(r.root),
    registry_path: str(r.registry_path),
    git_head: optStr(r.git_head),
    today: str(r.today),
    projection: {
      file_edges: num(p.file_edges),
      structural: num(p.structural),
      unowned: num(p.unowned),
      internal: num(p.internal),
      hierarchy: num(p.hierarchy),
      declared: num(p.declared),
      implied: num(p.implied),
      undeclared: num(p.undeclared),
    },
    counts: normalizeTruthCounts(r.counts, findings),
    enforced_violations: Array.isArray(r.enforced_violations)
      ? arr(r.enforced_violations).map(normalizeTruthFinding)
      : findings.filter(isEnforcedTruthFinding),
    findings,
    purity: {
      schema_version: num(pur.schema_version, 1),
      clean: typeof pur.clean === "boolean" ? pur.clean : purErr === 0,
      counts: { error: purErr, warn: num(purCounts.warn), by_code: numRecord(purCounts.by_code) },
      findings: purFindings,
    },
    graph: {
      units: num(g.units),
      files: num(g.files),
      edges: num(g.edges),
      diagnostics: num(g.diagnostics),
    },
  };
}

export function parseFeatureTruthResponse(value: unknown): FeatureTruthResponse {
  if (!isRecord(value)) throw new Error("Invalid truth response: expected a JSON object");
  if (typeof value.schema_version !== "number" || !Number.isFinite(value.schema_version)) {
    throw new Error("Invalid truth response: missing numeric schema_version");
  }
  if (!isRecord(value.counts)) throw new Error("Invalid truth response: missing counts object");
  if (!Array.isArray(value.findings))
    throw new Error("Invalid truth response: missing findings array");
  if (!isRecord(value.purity) || !isRecord(value.purity.counts))
    throw new Error("Invalid truth response: missing purity object");
  if (!Array.isArray(value.purity.findings))
    throw new Error("Invalid truth response: missing purity.findings array");
  return normalizeFeatureTruth(value);
}

export interface TruthFindingFilter {
  code?: string;
  severity?: "all" | TruthSeverity;
  includeWaived?: boolean;
  query?: string;
}

export function filterTruthFindings(
  findings: readonly TruthFinding[],
  filter: TruthFindingFilter,
): TruthFinding[] {
  const code = filter.code && filter.code !== "all" ? filter.code : null;
  const severity = filter.severity && filter.severity !== "all" ? filter.severity : null;
  const includeWaived = filter.includeWaived !== false;
  const needle = filter.query?.trim().toLowerCase() ?? "";
  return findings.filter((f) => {
    if (
      (!includeWaived && f.waived) ||
      (code && f.code !== code) ||
      (severity && f.severity !== severity)
    )
      return false;
    if (!needle) return true;
    return [
      f.code,
      f.fix,
      ...f.from_any_of,
      ...f.to_any_of,
      ...f.features,
      ...f.evidence.flatMap((e) => [e.from, e.to, e.via ?? ""]),
    ].some((s) => s.toLowerCase().includes(needle));
  });
}

export function filterPurityFindings(
  findings: readonly PurityFinding[],
  filter: { code?: string; severity?: "all" | TruthSeverity; query?: string },
): PurityFinding[] {
  const code = filter.code && filter.code !== "all" ? filter.code : null;
  const severity = filter.severity && filter.severity !== "all" ? filter.severity : null;
  const needle = filter.query?.trim().toLowerCase() ?? "";
  return findings.filter((f) => {
    if ((code && f.code !== code) || (severity && f.severity !== severity)) return false;
    if (!needle) return true;
    return [f.code, f.feature_id, f.detail, f.fix, ...f.sample_paths].some((s) =>
      s.toLowerCase().includes(needle),
    );
  });
}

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

export const truthCodeLabel = (code: string): string => TRUTH_CODE_LABELS[code] ?? code;
export const purityCodeLabel = (code: string): string => PURITY_CODE_LABELS[code] ?? code;
