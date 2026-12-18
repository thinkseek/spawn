import { ArrowUpRight, FlaskConical, Network, Search, X } from "lucide-react";
import { useMemo, useState } from "react";

import {
  categoryLabel, etaConversionOf, filterAbExperiments, formatMetricPair, formatSpeedup,
  resolveExperimentFeature, sourceLabel, type AbCategory, type AbExperiment, type AbFilter,
  type AbGainsSummary, type AbSourceKind, type FeatureLookup,
} from "../../abExperiments";
import { relativeTime } from "../../format";
import { handleHashLinkClick } from "../../navigation";
import { Card, CardHeader, EmptyState, FOCUS_RING, INSET_BOX, TD_CLS, TH_CLS, ToneChip, cx, useLocale } from "../ui";

const CATS: ReadonlyArray<{ id: AbCategory | "all"; zh: string; en: string }> = [
  { id: "all", zh: "全部", en: "All" }, { id: "feature", zh: "功能", en: "Feature" },
  { id: "performance", zh: "性能", en: "Perf" }, { id: "policy", zh: "策略", en: "Policy" },
];
const SRCS: ReadonlyArray<{ id: AbSourceKind | "all"; zh: string; en: string }> = [
  { id: "all", zh: "全部来源", en: "All" }, { id: "paired_ab", zh: "配对 A/B", en: "Paired A/B" },
  { id: "metric_gate", zh: "指标门禁", en: "Metric" }, { id: "direct_gate", zh: "功能门禁", en: "Direct" },
];
const VERDICTS: ReadonlyArray<{ id: AbFilter["verdict"]; zh: string; en: string }> = [
  { id: "all", zh: "全部结论", en: "All" }, { id: "accepted", zh: "通过", en: "Accepted" }, { id: "rejected", zh: "拒绝", en: "Rejected" },
];
const pill = (on: boolean) => cx("rounded-chip px-2 py-0.5 text-micro font-medium transition-colors", on ? "bg-primary text-primary-foreground" : "bg-inset text-muted-foreground hover:bg-surface-hover hover:text-foreground", FOCUS_RING);
const vTone = (e: AbExperiment): "ok" | "fail" | "idle" =>
  e.gate_verdict !== "accepted" || e.bench_verdict === "regressed" ? "fail" : e.bench_verdict === "improved" || (e.speedup !== null && e.speedup > 1.05) ? "ok" : "idle";

export function AbAutomationWorkbench(p: {
  scopeTitle: string;
  missionId: number | null;
  missionChoices: readonly { id: number; label: string }[];
  onSelectMission: (missionId: number | null) => void;
  gains: AbGainsSummary;
  experiments: readonly AbExperiment[];
  featureLookup: FeatureLookup;
  initialFeatureId?: string | null;
  onClearFeatureParam?: () => void;
  onNavigateHash?: (hash: string) => void;
}) {
  const { locale, t } = useLocale();
  const [category, setCategory] = useState<AbCategory | "all">("all");
  const [source, setSource] = useState<AbSourceKind | "all">("all");
  const [verdict, setVerdict] = useState<AbFilter["verdict"]>("all");
  const [featureFilter, setFeatureFilter] = useState<string | null>(p.initialFeatureId ?? null);
  const [query, setQuery] = useState("");
  const activeFeature = featureFilter ?? p.initialFeatureId ?? null;
  const filtered = useMemo(
    () => filterAbExperiments(p.experiments, { category, source, verdict, featureId: activeFeature, query }, p.featureLookup),
    [p.experiments, category, source, verdict, activeFeature, query, p.featureLookup],
  );
  const stats = useMemo(() => {
    const byCat = { feature: 0, performance: 0, policy: 0 };
    let accepted = 0, rejected = 0;
    for (const e of p.experiments) {
      byCat[e.category] += 1;
      if (e.gate_verdict === "accepted") accepted += 1;
      else if (e.gate_verdict === "rejected") rejected += 1;
    }
    return { byCat, accepted, rejected };
  }, [p.experiments]);
  const latestChained = p.gains.chained_amdahl_e2e_speedup ?? [...p.experiments].reverse().find((e) => e.chained_e2e_speedup !== null)?.chained_e2e_speedup ?? null;

  return (
    <Card>
      <CardHeader
        icon={<FlaskConical size={15} className="text-success" />}
        title={t(`A/B 自动化实验台 · ${p.scopeTitle}`, `A/B Automation Ledger · ${p.scopeTitle}`)}
        meta={t(`${p.experiments.length} 条来时轨迹 · ${p.gains.samples} 次配对基准`, `${p.experiments.length} trail runs · ${p.gains.samples} paired`)}
      />
      <div className="flex flex-col gap-3 p-4">
        {p.missionChoices.length > 0 && (
          <div className="flex flex-wrap items-center gap-1.5 text-micro">
            <span className="text-faint-foreground">{t("项目视图：", "Project:")}</span>
            <button type="button" onClick={() => p.onSelectMission(null)} className={pill(p.missionId === null)}>{t("全舰队", "Fleet")}</button>
            {p.missionChoices.map((m) => (
              <button key={m.id} type="button" onClick={() => p.onSelectMission(m.id)} className={pill(p.missionId === m.id)}>{m.label}</button>
            ))}
          </div>
        )}
        <div className="grid grid-cols-2 gap-2.5 sm:grid-cols-4">
          <KpiTile label={t("累积 Amdahl E2E", "Chained Amdahl E2E")} value={formatSpeedup(latestChained)} sub={t(`提升 ${p.gains.improved} · 持平 ${p.gains.neutral_plateau} · 回退 ${p.gains.regressed}`, `${p.gains.improved} up · ${p.gains.neutral_plateau} flat · ${p.gains.regressed} reg`)} accent={latestChained !== null && latestChained > 1.01 ? "text-success" : undefined} />
          <KpiTile label={t("裸锚实测 · 折算 η", "Bare Anchor · η")} value={formatSpeedup(p.gains.latest_anchor_e2e_speedup)} sub={p.gains.eta_conversion !== null ? t(`折算率 η = ${(p.gains.eta_conversion * 100).toFixed(1)}%`, `conversion η = ${(p.gains.eta_conversion * 100).toFixed(1)}%`) : t("等待裸锚对账样本", "awaiting bare anchor")} />
          <KpiTile label={t("通过 / 拒绝", "Accepted / Rejected")} value={`${stats.accepted} / ${stats.rejected}`} sub={t(`共 ${p.experiments.length} 次门禁记录`, `${p.experiments.length} gated runs`)} />
          <KpiTile label={t("优化维度分布", "Optimization Mix")} value={`${stats.byCat.feature} / ${stats.byCat.performance} / ${stats.byCat.policy}`} sub={t("功能 · 性能 · 策略", "feature · perf · policy")} />
        </div>
        <div className="flex flex-wrap items-center gap-2 border-y border-surface-border py-2">
          <div className="flex flex-wrap items-center gap-1">{CATS.map((o) => <button key={o.id} type="button" onClick={() => setCategory(o.id)} className={pill(category === o.id)}>{t(o.zh, o.en)}</button>)}</div>
          <span className="h-3.5 w-px bg-surface-border" aria-hidden="true" />
          <div className="flex flex-wrap items-center gap-1">{SRCS.map((o) => <button key={o.id} type="button" onClick={() => setSource(o.id)} className={pill(source === o.id)}>{t(o.zh, o.en)}</button>)}</div>
          <span className="h-3.5 w-px bg-surface-border" aria-hidden="true" />
          <div className="flex flex-wrap items-center gap-1">{VERDICTS.map((o) => <button key={o.id} type="button" onClick={() => setVerdict(o.id)} className={pill(verdict === o.id)}>{t(o.zh, o.en)}</button>)}</div>
          {activeFeature && (
            <button type="button" onClick={() => { setFeatureFilter(null); p.onClearFeatureParam?.(); }} className={cx("inline-flex items-center gap-1 rounded-chip bg-info-tint px-2 py-0.5 font-mono text-micro text-info", FOCUS_RING)}>
              <Network size={11} />{activeFeature}<X size={11} />
            </button>
          )}
          <label className="relative ml-auto min-w-[160px] flex-1 sm:max-w-[230px]">
            <Search size={12} className="pointer-events-none absolute top-1/2 left-2.5 -translate-y-1/2 text-faint-foreground" />
            <input type="search" value={query} onChange={(e) => setQuery(e.target.value)} placeholder={t("筛选阶段 / 提交 / 能力…", "Filter stage / SHA / feature…")} className={cx("h-7 w-full rounded-control border border-surface-border bg-page-canvas pr-2 pl-7 text-caption text-foreground placeholder:text-faint-foreground", FOCUS_RING)} />
          </label>
        </div>
        {filtered.length === 0 ? (
          <EmptyState icon={<FlaskConical size={18} />} title={t("当前筛选下暂无 A/B 实验", "No A/B experiments match")} hint={t("当 Spawn 或 PA 等项目的门禁产出配对基准、指标或交付记录时，来时的每一步都会自动呈现在此。", "Paired A/B benchmarks, metric gates, and landed runs appear here automatically.")} />
        ) : (
          <div className="max-h-[380px] overflow-auto rounded-control border border-surface-border">
            <table className="w-full border-collapse text-left text-caption">
              <thead className="sticky top-0 bg-surface">
                <tr className="border-b border-surface-border">
                  <th className={TH_CLS}>{t("步骤", "Step")}</th>
                  <th className={TH_CLS}>{t("实验 / 阶段", "Experiment")}</th>
                  <th className={TH_CLS}>{t("维度", "Kind")}</th>
                  <th className={TH_CLS}>{t("基线 → 候选", "Base → Cand")}</th>
                  <th className={TH_CLS}>{t("单步", "Step")}</th>
                  <th className={TH_CLS}>{t("累积 E2E", "Chained")}</th>
                  <th className={TH_CLS}>Feature Map</th>
                  <th className={TH_CLS}>{t("结论", "Verdict")}</th>
                </tr>
              </thead>
              <tbody className="divide-y divide-surface-border">
                {[...filtered].reverse().map((exp, idx) => {
                  const fid = resolveExperimentFeature(exp, p.featureLookup);
                  const eta = etaConversionOf(exp);
                  const mid = exp.mission_id ?? p.missionId;
                  const fHref = `#/features${mid !== null ? `?mission=${mid}` : ""}`;
                  return (
                    <tr key={`${exp.seq}-${idx}`} className="transition-colors hover:bg-surface-hover">
                      <td className={cx(TD_CLS, "tnum font-mono text-faint-foreground")}><div>#{filtered.length - idx}</div><div className="text-micro">{relativeTime(exp.at_ms, locale)}</div></td>
                      <td className={cx(TD_CLS, "max-w-[260px]")}>
                        <div className="truncate font-medium text-foreground" title={exp.title || exp.stage_id || ""}>{exp.stage_id ?? (exp.title || `#${exp.task_id ?? "?"}`)}</div>
                        <div className="truncate text-micro text-muted-foreground">{sourceLabel(exp.source_kind, locale)}{exp.candidate ? ` · ${exp.candidate}` : ""}{exp.stage_id && exp.title ? ` · ${exp.title}` : ""}</div>
                      </td>
                      <td className={TD_CLS}><ToneChip tone={exp.category === "policy" ? "warn" : exp.category === "performance" ? "info" : "idle"}>{categoryLabel(exp.category, locale)}</ToneChip></td>
                      <td className={cx(TD_CLS, "tnum font-mono text-micro text-muted-foreground")}>{formatMetricPair(exp)}</td>
                      <td className={cx(TD_CLS, "tnum font-mono")}>{formatSpeedup(exp.speedup)}</td>
                      <td className={cx(TD_CLS, "tnum font-mono font-medium text-success")}>
                        <div>{formatSpeedup(exp.chained_e2e_speedup)}</div>
                        {eta !== null && <div className="text-micro text-warning">{`η ${(eta * 100).toFixed(0)}%`}</div>}
                      </td>
                      <td className={TD_CLS}>
                        {fid ? (
                          <div className="inline-flex items-center gap-1">
                            <button type="button" onClick={() => setFeatureFilter(fid)} className={cx("inline-flex max-w-[140px] items-center gap-1 truncate rounded-chip bg-inset px-1.5 py-0.5 font-mono text-micro text-foreground hover:bg-surface-hover", FOCUS_RING)} title={p.featureLookup.byId.get(fid)?.title ?? fid}>
                              <Network size={10} className="shrink-0 text-info" /><span className="truncate">{fid}</span>
                            </button>
                            <a href={fHref} onClick={(e) => handleHashLinkClick(e, fHref, p.onNavigateHash)} className="text-faint-foreground hover:text-info" aria-label={t("前往 Feature Map", "Open Feature Map")}><ArrowUpRight size={12} /></a>
                          </div>
                        ) : <span className="text-micro text-faint-foreground">—</span>}
                      </td>
                      <td className={TD_CLS}><ToneChip tone={vTone(exp)}>{exp.bench_verdict ?? exp.gate_verdict}</ToneChip></td>
                    </tr>
                  );
                })}
              </tbody>
            </table>
          </div>
        )}
      </div>
    </Card>
  );
}

const KpiTile = (p: { label: string; value: string; sub: string; accent?: string }) => (
  <div className={cx(INSET_BOX, "flex flex-col gap-0.5 px-3 py-2")}>
    <span className="text-micro text-muted-foreground">{p.label}</span>
    <span className={cx("tnum font-mono text-title font-semibold text-foreground", p.accent)}>{p.value}</span>
    <span className="truncate text-micro text-faint-foreground">{p.sub}</span>
  </div>
);
