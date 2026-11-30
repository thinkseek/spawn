import {
  AlertTriangle,
  CheckCircle2,
  CircleDashed,
  GitBranch,
  RefreshCw,
  ShieldAlert,
  ShieldCheck,
} from "lucide-react";
import { useMemo, useState } from "react";

import {
  filterPurityFindings,
  filterTruthFindings,
  isEnforcedTruthFinding,
  purityCodeLabel,
  truthCodeLabel,
  truthVerdict,
  type FeatureTruthResponse,
  type PurityFinding,
  type TruthFinding,
  type TruthSeverity,
} from "../../featureCoverage";
import { Card, CardHeader, FOCUS_RING, cx, tr, useLocale } from "../ui";

interface DependencyTruthPanelProps {
  data: FeatureTruthResponse | null;
  loading: boolean;
  error: string | null;
  onRetry?: () => void;
}

const TRUTH_CODES = [
  "under_declared",
  "implied_only",
  "test_only_undeclared",
  "ghost",
  "inverted",
  "unverifiable",
  "static_cycle",
  "basis_without_note",
  "kernel_leak",
  "entrypoint_imported",
  "waiver_unused",
] as const;

const SEVERITIES: Array<"all" | TruthSeverity> = ["all", "error", "warn", "info"];

/** The Coverage tab's dependency checks (`/api/features/truth`): one line of
 * verdicts, then the findings and purity issues, each only when present. */
export function DependencyTruthPanel({
  data,
  loading,
  error,
  onRetry,
}: DependencyTruthPanelProps) {
  const { locale } = useLocale();
  const [severity, setSeverity] = useState<"all" | TruthSeverity>("all");
  const [code, setCode] = useState<string>("all");
  const [query, setQuery] = useState<string>("");
  const [includeWaived, setIncludeWaived] = useState<boolean>(true);

  const filteredFindings = useMemo(
    () =>
      data
        ? filterTruthFindings(data.findings, { code, severity, includeWaived, query })
        : [],
    [data, code, severity, includeWaived, query],
  );
  const filteredPurity = useMemo(
    () =>
      data
        ? filterPurityFindings(data.purity.findings, { severity, query })
        : [],
    [data, severity, query],
  );

  if (!data) {
    return (
      <Card className="px-4 py-3">
        <div className="flex flex-wrap items-center justify-between gap-2">
          <div className="flex items-center gap-2 text-caption text-muted-foreground">
            <GitBranch size={14} className="shrink-0 text-faint-foreground" />
            <span>
              {loading
                ? tr(locale, "正在读取依赖校验…", "Loading dependency checks…")
                : error
                  ? tr(locale, `依赖校验不可用：${error}`, `Dependency checks unavailable: ${error}`)
                  : tr(locale, "依赖校验尚未读取。", "Dependency checks have not loaded yet.")}
            </span>
          </div>
          {onRetry && !loading && (
            <button
              type="button"
              onClick={onRetry}
              className={cx(
                "inline-flex h-7 items-center gap-1.5 rounded-control border border-surface-border bg-page-canvas px-2.5 text-micro font-medium text-muted-foreground hover:text-foreground",
                FOCUS_RING,
              )}
            >
              <RefreshCw size={11} />
              {tr(locale, "重试", "Retry")}
            </button>
          )}
        </div>
      </Card>
    );
  }

  const { counts, purity, projection, graph } = data;
  const verdict = truthVerdict(data);
  const presentCodes = TRUTH_CODES.filter((known) => (counts.by_code[known] ?? 0) > 0);

  return (
    <div className="flex flex-col gap-3" data-testid="dependency-truth-panel">
      <Card className="px-4 py-2.5">
        <div className="flex flex-wrap items-center gap-x-3 gap-y-1.5">
          <span
            data-testid="truth-status-badge"
            data-verdict={verdict.kind}
            className={cx(
              "inline-flex items-center gap-1 rounded-chip px-2 py-0.5 text-micro font-medium",
              verdict.kind === "violations"
                ? "bg-fail-tint text-destructive"
                : verdict.kind === "warnings"
                  ? "bg-wait-tint text-warning"
                  : verdict.kind === "unchecked"
                    ? "bg-muted text-muted-foreground"
                    : "bg-ok-tint text-success",
            )}
          >
            {verdict.kind === "violations" ? (
              <ShieldAlert size={12} />
            ) : verdict.kind === "warnings" ? (
              <AlertTriangle size={12} />
            ) : verdict.kind === "unchecked" ? (
              <CircleDashed size={12} />
            ) : (
              <ShieldCheck size={12} />
            )}
            {verdict.kind === "violations"
              ? tr(locale, `${verdict.count} 项强制违规`, `${verdict.count} enforced violation${verdict.count === 1 ? "" : "s"}`)
              : verdict.kind === "warnings"
                ? tr(locale, `${verdict.count} 项警告`, `${verdict.count} warning${verdict.count === 1 ? "" : "s"}`)
                : verdict.kind === "unchecked"
                  ? tr(locale, "未校验：分析了 0 个代码单元", "Not checked: 0 code units analysed")
                  : tr(locale, "依赖声明一致", "Dependencies match")}
          </span>
          <span
            data-testid="purity-status-badge"
            className={cx(
              "inline-flex items-center gap-1 rounded-chip px-2 py-0.5 text-micro font-medium",
              purity.clean ? "bg-ok-tint text-success" : "bg-fail-tint text-destructive",
            )}
          >
            {purity.clean ? <CheckCircle2 size={12} /> : <ShieldAlert size={12} />}
            {purity.clean
              ? tr(locale, "语义纯净", "Purity clean")
              : tr(locale, `纯净度：${purity.counts.error} 错误 / ${purity.counts.warn} 警告`, `Purity: ${purity.counts.error} err / ${purity.counts.warn} warn`)}
          </span>
          <span className="tnum text-caption text-muted-foreground">
            {tr(
              locale,
              `${graph.files} 个文件 · ${projection.file_edges} 条依赖：${projection.declared} 已声明，${projection.implied} 隐含，${projection.undeclared} 未声明`,
              `${graph.files} files · ${projection.file_edges} edges: ${projection.declared} declared, ${projection.implied} implied, ${projection.undeclared} undeclared`,
            )}
          </span>
        </div>
      </Card>

      {data.findings.length > 0 && (
        <Card>
          <CardHeader
            title={tr(locale, "依赖真值发现", "Dependency findings")}
            meta={
              <span className="tnum">
                {filteredFindings.length}/{data.findings.length}
              </span>
            }
          />
          <div className="flex flex-wrap items-center gap-2 border-b border-surface-border px-4 py-2.5">
            <div className="flex items-center gap-1" role="group" aria-label={tr(locale, "按严重度筛选", "Filter by severity")}>
              {SEVERITIES.map((item) => (
                <button
                  key={item}
                  type="button"
                  onClick={() => setSeverity(item)}
                  aria-pressed={severity === item}
                  className={cx(
                    "rounded-chip px-2 py-0.5 text-micro font-medium transition-colors",
                    FOCUS_RING,
                    severity === item
                      ? "bg-foreground text-background"
                      : "bg-muted text-muted-foreground hover:text-foreground",
                  )}
                >
                  {item === "all" ? tr(locale, "全部", "All") : item}
                </button>
              ))}
            </div>

            {presentCodes.length > 1 && (
              <select
                aria-label={tr(locale, "按问题类型筛选", "Filter by finding code")}
                value={code}
                onChange={(event) => setCode(event.target.value)}
                className={cx(
                  "h-7 rounded-control border border-surface-border bg-surface px-2 text-micro text-foreground",
                  FOCUS_RING,
                )}
              >
                <option value="all">{tr(locale, "全部类型", "All codes")}</option>
                {presentCodes.map((known) => (
                  <option key={known} value={known}>
                    {truthCodeLabel(known)} ({counts.by_code[known] ?? 0})
                  </option>
                ))}
              </select>
            )}

            <input
              type="search"
              value={query}
              onChange={(event) => setQuery(event.target.value)}
              placeholder={tr(locale, "按能力、类型或路径筛选…", "Filter by feature, code or path…")}
              aria-label={tr(locale, "搜索依赖与纯度问题", "Search dependency and purity findings")}
              className={cx(
                "h-7 min-w-0 flex-1 basis-48 rounded-control border border-surface-border bg-surface px-2.5 text-caption text-foreground placeholder:text-faint-foreground",
                FOCUS_RING,
              )}
            />

            {counts.waived > 0 && (
              <label className="inline-flex cursor-pointer items-center gap-1.5 text-micro text-muted-foreground">
                <input
                  type="checkbox"
                  checked={includeWaived}
                  onChange={(event) => setIncludeWaived(event.target.checked)}
                  className="accent-foreground"
                />
                {tr(locale, `显示已豁免（${counts.waived}）`, `Show waived (${counts.waived})`)}
              </label>
            )}
          </div>

          {filteredFindings.length === 0 ? (
            <p className="px-4 py-3 text-caption text-muted-foreground">
              {tr(locale, "没有符合筛选条件的发现。", "No findings match the current filter.")}
            </p>
          ) : (
            <ul className="divide-y divide-surface-border">
              {filteredFindings.map((finding, index) => (
                <TruthFindingRow
                  key={`${finding.code}:${finding.from_any_of.join(",")}:${finding.to_any_of.join(",")}:${finding.features.join(",")}:${index}`}
                  finding={finding}
                />
              ))}
            </ul>
          )}
        </Card>
      )}

      {data.purity.findings.length > 0 && (
        <Card>
          <CardHeader
            icon={<ShieldAlert size={14} />}
            title={tr(locale, "语义纯净度问题", "Semantic purity findings")}
            meta={
              <span className="tnum">
                {purity.counts.error} error / {purity.counts.warn} warn
              </span>
            }
          />
          {filteredPurity.length === 0 ? (
            <p className="px-4 py-3 text-caption text-muted-foreground">
              {tr(locale, "没有符合筛选条件的纯净度问题。", "No purity findings match the current filter.")}
            </p>
          ) : (
            <ul className="divide-y divide-surface-border">
              {filteredPurity.map((finding, index) => (
                <PurityFindingRow key={`${finding.code}:${finding.feature_id}:${index}`} finding={finding} />
              ))}
            </ul>
          )}
        </Card>
      )}
    </div>
  );
}

function severityPillClass(severity: TruthSeverity): string {
  switch (severity) {
    case "error":
      return "bg-fail-tint text-destructive";
    case "warn":
      return "bg-wait-tint text-warning";
    case "info":
      return "bg-info-tint text-info";
  }
}

function TruthFindingRow({ finding }: { finding: TruthFinding }) {
  const enforced = isEnforcedTruthFinding(finding);
  const subject =
    finding.from_any_of.length > 0 || finding.to_any_of.length > 0
      ? `${finding.from_any_of.join(" | ")} → ${finding.to_any_of.join(" | ")}`
      : finding.features.join(" ↔ ");

  return (
    <li className="space-y-1.5 px-4 py-3">
      <div className="flex flex-wrap items-center gap-1.5">
        <span
          className={cx(
            "rounded-chip px-1.5 py-px text-micro font-medium",
            severityPillClass(finding.severity),
          )}
        >
          {finding.severity}
        </span>
        <span className="rounded-chip bg-muted px-1.5 py-px font-mono text-micro text-foreground">
          {finding.code}
        </span>
        {enforced && (
          <span className="rounded-chip bg-fail-tint px-1.5 py-px text-micro font-medium text-destructive">
            enforced
          </span>
        )}
        {finding.waived && (
          <span className="rounded-chip bg-surface-selected px-1.5 py-px text-micro text-muted-foreground">
            waived
          </span>
        )}
        {subject && (
          <span className="min-w-0 font-mono text-caption font-medium text-foreground">
            {subject}
          </span>
        )}
      </div>

      {finding.fix && <p className="text-caption text-muted-foreground">{finding.fix}</p>}

      {finding.evidence.length > 0 && (
        <ul className="space-y-1 rounded-control border border-surface-border bg-page-canvas px-3 py-2 font-mono text-micro">
          {finding.evidence.map((edge, idx) => (
            <li
              key={`${edge.from}:${edge.line}:${edge.to}:${idx}`}
              className="flex flex-wrap items-baseline gap-1.5 text-muted-foreground"
            >
              <span className="text-foreground">
                {edge.from}:{edge.line}
              </span>
              <span>→</span>
              <span className="text-foreground">{edge.to}</span>
              <span className="rounded bg-muted px-1 py-px text-faint-foreground">
                {edge.kind} · {edge.scope}
              </span>
              {edge.via && <span className="text-faint-foreground">(via {edge.via})</span>}
            </li>
          ))}
          {finding.evidence_total > finding.evidence.length && (
            <li className="text-faint-foreground">
              +{finding.evidence_total - finding.evidence.length} more evidence edge
              {finding.evidence_total - finding.evidence.length === 1 ? "" : "s"}
            </li>
          )}
        </ul>
      )}

      {finding.suppressed && finding.suppressed.pairs.length > 0 && (
        <p className="text-micro text-faint-foreground">
          Suppressed within cycle: {finding.suppressed.total} edge group
          {finding.suppressed.total === 1 ? "" : "s"} ({finding.suppressed.file_edges} prod file
          edges).
        </p>
      )}
    </li>
  );
}

function PurityFindingRow({ finding }: { finding: PurityFinding }) {
  return (
    <li className="space-y-1.5 px-4 py-3">
      <div className="flex flex-wrap items-center gap-1.5">
        <span
          className={cx(
            "rounded-chip px-1.5 py-px text-micro font-medium",
            severityPillClass(finding.severity),
          )}
        >
          {finding.severity}
        </span>
        <span className="rounded-chip bg-muted px-1.5 py-px font-mono text-micro text-foreground">
          {purityCodeLabel(finding.code)}
        </span>
        <span className="font-mono text-caption font-medium text-foreground">
          {finding.feature_id}
        </span>
      </div>
      <p className="text-caption text-muted-foreground">{finding.detail}</p>
      {finding.sample_paths.length > 0 && (
        <div className="flex flex-wrap gap-1 font-mono text-micro">
          {finding.sample_paths.map((sample) => (
            <span
              key={sample}
              className="rounded bg-page-canvas px-1.5 py-0.5 text-muted-foreground ring-1 ring-surface-border"
            >
              {sample}
            </span>
          ))}
        </div>
      )}
      {finding.fix && <p className="text-micro text-faint-foreground">Fix: {finding.fix}</p>}
    </li>
  );
}
