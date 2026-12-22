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
  type TruthSeverity,
} from "../../featureCoverage";
import {
  BTN_SUBTLE,
  CHIP_MUTED,
  Card,
  CardHeader,
  FOCUS_RING,
  INSET_BOX,
  ToneChip,
  cx,
  useLocale,
  type Tone,
} from "../ui";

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
const SEV_TONE: Record<TruthSeverity, Tone> = { error: "fail", warn: "warn", info: "info" };
const VERDICT_META = {
  violations: { tone: "fail" as Tone, Icon: ShieldAlert },
  warnings: { tone: "warn" as Tone, Icon: AlertTriangle },
  unchecked: { tone: "idle" as Tone, Icon: CircleDashed },
  match: { tone: "ok" as Tone, Icon: ShieldCheck },
} as const;

export function DependencyTruthPanel(p: {
  data: FeatureTruthResponse | null;
  loading: boolean;
  error: string | null;
  onRetry?: () => void;
}) {
  const { data, loading, error, onRetry } = p;
  const { t } = useLocale();
  const [severity, setSeverity] = useState<"all" | TruthSeverity>("all");
  const [code, setCode] = useState("all");
  const [query, setQuery] = useState("");
  const [includeWaived, setIncludeWaived] = useState(true);

  const filteredFindings = useMemo(
    () => (data ? filterTruthFindings(data.findings, { code, severity, includeWaived, query }) : []),
    [data, code, severity, includeWaived, query],
  );
  const filteredPurity = useMemo(
    () => (data ? filterPurityFindings(data.purity.findings, { severity, query }) : []),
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
                ? t("正在读取依赖校验…", "Loading dependency checks…")
                : error
                  ? t(`依赖校验不可用：${error}`, `Dependency checks unavailable: ${error}`)
                  : t("依赖校验尚未读取。", "Dependency checks have not loaded yet.")}
            </span>
          </div>
          {onRetry && !loading && (
            <button type="button" onClick={onRetry} className={cx(BTN_SUBTLE, FOCUS_RING)}>
              <RefreshCw size={11} />
              {t("重试", "Retry")}
            </button>
          )}
        </div>
      </Card>
    );
  }

  const { counts, purity, projection, graph } = data;
  const verdict = truthVerdict(data);
  const presentCodes = TRUTH_CODES.filter((k) => (counts.by_code[k] ?? 0) > 0);
  const { tone: verdictTone, Icon: VerdictIcon } = VERDICT_META[verdict.kind];
  const verdictLabel =
    verdict.kind === "violations"
      ? t(`${verdict.count} 项强制违规`, `${verdict.count} enforced violation${verdict.count === 1 ? "" : "s"}`)
      : verdict.kind === "warnings"
        ? t(`${verdict.count} 项警告`, `${verdict.count} warning${verdict.count === 1 ? "" : "s"}`)
        : verdict.kind === "unchecked"
          ? t("未校验：分析了 0 个代码单元", "Not checked: 0 code units analysed")
          : t("依赖声明一致", "Dependencies match");

  return (
    <div className="flex flex-col gap-3" data-testid="dependency-truth-panel">
      <Card className="px-4 py-2.5">
        <div className="flex flex-wrap items-center gap-x-3 gap-y-1.5">
          <span data-testid="truth-status-badge" data-verdict={verdict.kind} className="inline-flex">
            <ToneChip tone={verdictTone} className="px-2 py-0.5">
              <VerdictIcon size={12} />
              {verdictLabel}
            </ToneChip>
          </span>
          <span data-testid="purity-status-badge" className="inline-flex">
            <ToneChip tone={purity.clean ? "ok" : "fail"} className="px-2 py-0.5">
              {purity.clean ? <CheckCircle2 size={12} /> : <ShieldAlert size={12} />}
              {purity.clean
                ? t("语义纯净", "Purity clean")
                : t(
                    `纯净度：${purity.counts.error} 错误 / ${purity.counts.warn} 警告`,
                    `Purity: ${purity.counts.error} err / ${purity.counts.warn} warn`,
                  )}
            </ToneChip>
          </span>
          <span className="tnum text-caption text-muted-foreground">
            {t(
              `${graph.files} 个文件 · ${projection.file_edges} 条依赖：${projection.declared} 已声明，${projection.implied} 隐含，${projection.undeclared} 未声明`,
              `${graph.files} files · ${projection.file_edges} edges: ${projection.declared} declared, ${projection.implied} implied, ${projection.undeclared} undeclared`,
            )}
          </span>
        </div>
      </Card>

      {data.findings.length > 0 && (
        <Card>
          <CardHeader
            title={t("依赖真值发现", "Dependency findings")}
            meta={<span className="tnum">{filteredFindings.length}/{data.findings.length}</span>}
          />
          <div className="flex flex-wrap items-center gap-2 border-b border-surface-border px-4 py-2.5">
            <div className="flex items-center gap-1" role="group" aria-label={t("按严重度筛选", "Filter by severity")}>
              {SEVERITIES.map((item) => (
                <button
                  key={item}
                  type="button"
                  onClick={() => setSeverity(item)}
                  aria-pressed={severity === item}
                  className={cx(
                    "rounded-chip px-2 py-0.5 text-micro font-medium transition-colors pointer-coarse:px-2.5 pointer-coarse:py-1.5",
                    FOCUS_RING,
                    severity === item
                      ? "bg-foreground text-background"
                      : "bg-muted text-muted-foreground hover:text-foreground",
                  )}
                >
                  {item === "all"
                    ? t("全部", "All")
                    : item === "error"
                      ? t("阻断", "error")
                      : item === "warn"
                        ? t("警告", "warn")
                        : t("提示", "info")}
                </button>
              ))}
            </div>
            {presentCodes.length > 1 && (
              <select
                aria-label={t("按问题类型筛选", "Filter by finding code")}
                value={code}
                onChange={(e) => setCode(e.target.value)}
                className={cx(
                  "h-7 rounded-control border border-surface-border bg-surface px-2 text-micro text-foreground",
                  FOCUS_RING,
                )}
              >
                <option value="all">{t("全部类型", "All codes")}</option>
                {presentCodes.map((k) => (
                  <option key={k} value={k}>
                    {truthCodeLabel(k)} ({counts.by_code[k] ?? 0})
                  </option>
                ))}
              </select>
            )}
            <input
              type="search"
              value={query}
              onChange={(e) => setQuery(e.target.value)}
              placeholder={t("按能力、类型或路径筛选…", "Filter by feature, code or path…")}
              aria-label={t("搜索依赖与纯度问题", "Search dependency and purity findings")}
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
                  onChange={(e) => setIncludeWaived(e.target.checked)}
                  className="accent-foreground"
                />
                {t(`显示已豁免（${counts.waived}）`, `Show waived (${counts.waived})`)}
              </label>
            )}
          </div>
          {filteredFindings.length === 0 ? (
            <p className="px-4 py-3 text-caption text-muted-foreground">
              {t("没有符合筛选条件的发现。", "No findings match the current filter.")}
            </p>
          ) : (
            <ul className="divide-y divide-surface-border">
              {filteredFindings.map((f, idx) => {
                const subject =
                  f.from_any_of.length || f.to_any_of.length
                    ? `${f.from_any_of.join(" | ")} → ${f.to_any_of.join(" | ")}`
                    : f.features.join(" ↔ ");
                return (
                  <li
                    key={`${f.code}:${f.from_any_of.join(",")}:${f.to_any_of.join(",")}:${f.features.join(",")}:${idx}`}
                    className="space-y-1.5 px-4 py-3"
                  >
                    <div className="flex flex-wrap items-center gap-1.5">
                      <ToneChip tone={SEV_TONE[f.severity]}>
                      {f.severity === "error" ? t("阻断", "error") : f.severity === "warn" ? t("警告", "warn") : t("提示", "info")}
                    </ToneChip>
                      <span className={cx("font-mono text-foreground", CHIP_MUTED)}>{f.code}</span>
                      {isEnforcedTruthFinding(f) && <ToneChip tone="fail">{t("强制门禁", "enforced")}</ToneChip>}
                      {f.waived && (
                        <span className="rounded-chip bg-surface-selected px-1.5 py-px text-micro text-muted-foreground">
                          {t("已豁免", "waived")}
                        </span>
                      )}
                      {subject && (
                        <span className="min-w-0 break-all font-mono text-caption font-medium text-foreground">
                          {subject}
                        </span>
                      )}
                    </div>
                    {f.fix && <p className="break-words text-caption text-muted-foreground">{f.fix}</p>}
                    {f.evidence.length > 0 && (
                      <ul className={cx("min-w-0 space-y-1 px-3 py-2 font-mono text-micro", INSET_BOX)}>
                        {f.evidence.map((e, i) => (
                          <li
                            key={`${e.from}:${e.line}:${e.to}:${i}`}
                            className="flex min-w-0 flex-wrap items-baseline gap-1.5 text-muted-foreground"
                          >
                            <span className="min-w-0 break-all text-foreground">{e.from}:{e.line}</span>
                            <span>→</span>
                            <span className="min-w-0 break-all text-foreground">{e.to}</span>
                            <span className="rounded bg-muted px-1 py-px text-faint-foreground">
                              {e.kind} · {e.scope}
                            </span>
                            {e.via && <span className="text-faint-foreground">({t(`经由 ${e.via}`, `via ${e.via}`)})</span>}
                          </li>
                        ))}
                        {f.evidence_total > f.evidence.length && (
                          <li className="text-faint-foreground">
                            {t(
                              `另有 ${f.evidence_total - f.evidence.length} 条依赖证据边`,
                              `+${f.evidence_total - f.evidence.length} more evidence edge${f.evidence_total - f.evidence.length === 1 ? "" : "s"}`,
                            )}
                          </li>
                        )}
                      </ul>
                    )}
                    {f.suppressed && f.suppressed.pairs.length > 0 && (
                      <p className="text-micro text-faint-foreground">
                        {t(
                          `环内已折叠：${f.suppressed.total} 组边（${f.suppressed.file_edges} 条生产文件依赖边）。`,
                          `Suppressed within cycle: ${f.suppressed.total} edge group${f.suppressed.total === 1 ? "" : "s"} (${f.suppressed.file_edges} prod file edges).`,
                        )}
                      </p>
                    )}
                  </li>
                );
              })}
            </ul>
          )}
        </Card>
      )}

      {data.purity.findings.length > 0 && (
        <Card>
          <CardHeader
            icon={<ShieldAlert size={14} />}
            title={t("语义纯净度问题", "Semantic purity findings")}
            meta={
              <span className="tnum">
                {t(`${purity.counts.error} 阻断 / ${purity.counts.warn} 警告`, `${purity.counts.error} error / ${purity.counts.warn} warn`)}
              </span>
            }
          />
          {filteredPurity.length === 0 ? (
            <p className="px-4 py-3 text-caption text-muted-foreground">
              {t("没有符合筛选条件的纯净度问题。", "No purity findings match the current filter.")}
            </p>
          ) : (
            <ul className="divide-y divide-surface-border">
              {filteredPurity.map((f, idx) => (
                <li key={`${f.code}:${f.feature_id}:${idx}`} className="space-y-1.5 px-4 py-3">
                  <div className="flex flex-wrap items-center gap-1.5">
                    <ToneChip tone={SEV_TONE[f.severity]}>
                      {f.severity === "error" ? t("阻断", "error") : f.severity === "warn" ? t("警告", "warn") : t("提示", "info")}
                    </ToneChip>
                    <span className={cx("font-mono text-foreground", CHIP_MUTED)}>
                      {purityCodeLabel(f.code)}
                    </span>
                    <span className="font-mono text-caption font-medium text-foreground">
                      {f.feature_id}
                    </span>
                  </div>
                  <p className="text-caption text-muted-foreground">{f.detail}</p>
                  {f.sample_paths.length > 0 && (
                    <div className="flex flex-wrap gap-1 font-mono text-micro">
                      {f.sample_paths.map((s) => (
                        <span
                          key={s}
                          className="rounded bg-page-canvas px-1.5 py-0.5 text-muted-foreground ring-1 ring-surface-border"
                        >
                          {s}
                        </span>
                      ))}
                    </div>
                  )}
                  {f.fix && (
                    <p className="text-micro text-faint-foreground">
                      {t(`修复建议：${f.fix}`, `Fix: ${f.fix}`)}
                    </p>
                  )}
                </li>
              ))}
            </ul>
          )}
        </Card>
      )}
    </div>
  );
}
