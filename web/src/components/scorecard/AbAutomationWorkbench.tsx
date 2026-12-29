import { ArrowUpRight, FlaskConical, GitCommitHorizontal, Network, Search, X } from "lucide-react";
import { useMemo, useState } from "react";

import {
  categoryLabel, etaConversionOf, filterAbExperiments, formatMetricPair, formatSpeedup,
  hasMeasuredSpeedup, resolveExperimentFeature, sourceLabel, verdictLabel,
  type AbCategory, type AbExperiment, type AbFilter, type AbGainsSummary, type AbSourceKind, type FeatureLookup,
} from "../../abExperiments";
import { relativeTime } from "../../format";
import { handleHashLinkClick } from "../../navigation";
import { Card, CardHeader, EmptyState, FOCUS_RING, INSET_BOX, TD_CLS, TH_CLS, ToneChip, cx, useLocale } from "../ui";
import { AbJourneyChart } from "./AbJourneyChart";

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
const pill = (on: boolean) => cx("inline-flex items-center justify-center rounded-chip px-2 py-0.5 text-micro font-medium transition-colors pointer-coarse:min-h-11 pointer-coarse:min-w-11 pointer-coarse:px-2.5", on ? "bg-primary text-primary-foreground" : "bg-inset text-muted-foreground hover:bg-surface-hover hover:text-foreground", FOCUS_RING);
const vTone = (e: AbExperiment): "ok" | "fail" | "idle" =>
  e.gate_verdict !== "accepted" || e.bench_verdict === "regressed" ? "fail" : e.bench_verdict === "improved" || (e.speedup !== null && e.speedup > 1.05) ? "ok" : "idle";

export function AbAutomationWorkbench(p: {
  scopeTitle: string;
  missionId: number | null;
  missionChoices?: readonly { id: number; label: string }[];
  onSelectMission?: (missionId: number | null) => void;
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
  const [selectedSeq, setSelectedSeq] = useState<number | null>(null);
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
  const selected = useMemo(() => filtered.find((e) => e.seq === selectedSeq) ?? filtered[filtered.length - 1] ?? null, [filtered, selectedSeq]);
  const selectedFid = selected ? resolveExperimentFeature(selected, p.featureLookup) : null;
  const latestChained = p.gains.chained_amdahl_e2e_speedup ?? [...p.experiments].reverse().find((e) => e.chained_e2e_speedup !== null)?.chained_e2e_speedup ?? null;
  const showSpeedupCols = useMemo(() => filtered.some(hasMeasuredSpeedup), [filtered]);
  const passRate = p.experiments.length > 0 ? Math.round((stats.accepted / p.experiments.length) * 100) : null;

  return (
    <Card className="overflow-hidden">
      <CardHeader
        icon={<FlaskConical size={15} className="text-success" />}
        title={t(`A/B 自动化实验台 · ${p.scopeTitle}`, `A/B Evolution Ledger · ${p.scopeTitle}`)}
        meta={t(`${p.experiments.length} 条进化记录 · ${p.gains.samples} 次配对基准`, `${p.experiments.length} evolution runs · ${p.gains.samples} paired`)}
      />
      <div className="flex min-w-0 flex-col gap-3 p-4">
        <div className="grid grid-cols-2 gap-2.5 md:grid-cols-4 [&>*]:min-w-0">
          {showSpeedupCols || p.gains.samples > 0 ? (
            <>
              <KpiTile label={t("端到端累积提速 (Amdahl E2E)", "Chained E2E Speedup")} value={formatSpeedup(latestChained)} sub={t(`提升 ${p.gains.improved} · 持平 ${p.gains.neutral_plateau} · 回退 ${p.gains.regressed}`, `${p.gains.improved} up · ${p.gains.neutral_plateau} flat · ${p.gains.regressed} reg`)} accent={latestChained !== null && latestChained > 1.01 ? "text-success" : undefined} />
              <KpiTile label={t("实测对账提速 · 折算率 η", "Bare Anchor · η")} value={formatSpeedup(p.gains.latest_anchor_e2e_speedup)} sub={p.gains.eta_conversion !== null ? t(`真实提速折算率 η = ${(p.gains.eta_conversion * 100).toFixed(1)}%`, `conversion η = ${(p.gains.eta_conversion * 100).toFixed(1)}%`) : t("等待端到端对账样本", "awaiting bare anchor")} />
            </>
          ) : (
            <>
              <KpiTile label={t("门禁通过率", "Gate Pass Rate")} value={passRate === null ? "—" : `${passRate}%`} sub={t(`近窗共 ${p.experiments.length} 次门禁`, `${p.experiments.length} gated runs in window`)} accent={passRate !== null && passRate >= 70 ? "text-success" : undefined} />
              <KpiTile label={t("配对性能基准", "Paired Benchmarks")} value={String(p.gains.samples)} sub={t("出现配对样本后自动展示 E2E 加速曲线", "Amdahl curve activates once paired runs land")} />
            </>
          )}
          <KpiTile label={t("通过 / 拒绝", "Accepted / Rejected")} value={`${stats.accepted} / ${stats.rejected}`} sub={t(`通过 ${stats.accepted} · 拒绝 ${stats.rejected}`, `${stats.accepted} accepted · ${stats.rejected} rejected`)} />
          <KpiTile label={t("优化维度分布", "Optimization Mix")} value={`${stats.byCat.feature} / ${stats.byCat.performance} / ${stats.byCat.policy}`} sub={t("功能 · 性能 · 策略", "feature · perf · policy")} />
        </div>
        <AbJourneyChart experiments={filtered} selectedSeq={selected?.seq ?? null} onSelect={(e) => setSelectedSeq(e.seq)} />
        <div className="flex min-w-0 flex-wrap items-center gap-2 border-y border-surface-border py-2">
          <div className="flex flex-wrap items-center gap-1" role="group" aria-label={t("优化维度筛选", "Filter by category")}>{CATS.map((o) => <button key={o.id} type="button" aria-pressed={category === o.id} onClick={() => setCategory(o.id)} className={pill(category === o.id)}>{t(o.zh, o.en)}</button>)}</div>
          <span className="hidden h-3.5 w-px bg-surface-border sm:block" aria-hidden="true" />
          <div className="flex flex-wrap items-center gap-1" role="group" aria-label={t("来源筛选", "Filter by source")}>{SRCS.map((o) => <button key={o.id} type="button" aria-pressed={source === o.id} onClick={() => setSource(o.id)} className={pill(source === o.id)}>{t(o.zh, o.en)}</button>)}</div>
          <span className="hidden h-3.5 w-px bg-surface-border sm:block" aria-hidden="true" />
          <div className="flex flex-wrap items-center gap-1" role="group" aria-label={t("结论筛选", "Filter by verdict")}>{VERDICTS.map((o) => <button key={o.id} type="button" aria-pressed={verdict === o.id} onClick={() => setVerdict(o.id)} className={pill(verdict === o.id)}>{t(o.zh, o.en)}</button>)}</div>
          {activeFeature && (
            <button type="button" onClick={() => { setFeatureFilter(null); p.onClearFeatureParam?.(); }} className={cx("inline-flex items-center gap-1 rounded-chip bg-info-tint px-2 py-0.5 font-mono text-micro text-info pointer-coarse:min-h-11 pointer-coarse:min-w-11", FOCUS_RING)}>
              <Network size={11} />{activeFeature}<X size={11} />
            </button>
          )}
          <label className="relative ml-auto min-w-[160px] flex-1 sm:max-w-[230px]">
            <Search size={12} className="pointer-events-none absolute top-1/2 left-2.5 -translate-y-1/2 text-faint-foreground" aria-hidden="true" />
            <input type="search" value={query} onChange={(e) => setQuery(e.target.value)} aria-label={t("筛选阶段、提交或能力", "Filter stage, commit, or feature")} placeholder={t("筛选阶段 / 提交 / 能力…", "Filter stage / SHA / feature…")} className={cx("h-7 w-full rounded-control border border-surface-border bg-page-canvas pr-2 pl-7 text-caption text-foreground placeholder:text-faint-foreground pointer-coarse:h-11", FOCUS_RING)} />
          </label>
        </div>
        {filtered.length === 0 ? (
          <EmptyState icon={<FlaskConical size={18} />} title={t("当前筛选下暂无 A/B 实验", "No A/B experiments match")} hint={t("当 Spawn 或 PA 等项目的门禁产出配对基准、指标或交付记录时，来时的每一步都会自动呈现在此。", "Paired A/B benchmarks, metric gates, and landed runs appear here automatically.")} />
        ) : (
          <div className="grid min-w-0 grid-cols-1 gap-3 xl:grid-cols-[minmax(0,1fr)_300px]">
            <div data-allow-x-scroll="true" className="relative min-w-0 max-h-[380px] overflow-x-auto overflow-y-auto rounded-control border border-surface-border">
              <table className="w-full border-collapse text-left text-caption">
                <thead className="sticky top-0 bg-surface">
                  <tr className="border-b border-surface-border">
                    <th className={cx(TH_CLS, "whitespace-nowrap")}>{t("步骤", "Step")}</th>
                    <th className={cx(TH_CLS, "whitespace-nowrap")}>{t("实验 / 阶段", "Experiment")}</th>
                    <th className={cx(TH_CLS, "whitespace-nowrap")}>{t("维度", "Kind")}</th>
                    {showSpeedupCols && <th className={cx(TH_CLS, "whitespace-nowrap")}>{t("基线 → 候选", "Base → Cand")}</th>}
                    {showSpeedupCols && <th className={cx(TH_CLS, "whitespace-nowrap")}>{t("单步", "Step")}</th>}
                    {showSpeedupCols && <th className={cx(TH_CLS, "whitespace-nowrap")}>{t("累积 E2E", "Chained")}</th>}
                    <th className={cx(TH_CLS, "whitespace-nowrap")}>{t("能力地图", "Feature Map")}</th>
                    <th className={cx(TH_CLS, "whitespace-nowrap")}>{t("结论", "Verdict")}</th>
                  </tr>
                </thead>
                <tbody className="divide-y divide-surface-border">
                  {[...filtered].reverse().map((exp, idx) => {
                    const fid = resolveExperimentFeature(exp, p.featureLookup);
                    const eta = etaConversionOf(exp);
                    const mid = exp.mission_id ?? p.missionId;
                    const fHref = `#/features${mid !== null ? `?mission=${mid}` : ""}`;
                    const vText = verdictLabel(exp.bench_verdict ?? exp.gate_verdict, locale);
                    const expLabel = exp.stage_id ?? (exp.title || `#${exp.task_id ?? "?"}`);
                    const expTitle = exp.title || exp.stage_id || expLabel;
                    const expSub = `${sourceLabel(exp.source_kind, locale)}${exp.candidate ? ` · ${exp.candidate}` : ""}${exp.stage_id && exp.title ? ` · ${exp.title}` : ""}`;
                    const fidTitle = fid ? (p.featureLookup.byId.get(fid)?.title ?? fid) : "";
                    return (
                      <tr key={`${exp.seq}-${idx}`} onClick={() => setSelectedSeq(exp.seq)} className={cx("cursor-pointer transition-colors hover:bg-surface-hover", selected?.seq === exp.seq && "bg-surface-selected/70")}>
                        <td className={cx(TD_CLS, "tnum whitespace-nowrap font-mono text-faint-foreground")}><div>#{filtered.length - idx}</div><div className="text-micro">{relativeTime(exp.at_ms, locale)}</div></td>
                        <td className={cx(TD_CLS, "max-w-[220px]")}>
                          <button
                            type="button"
                            onClick={(e) => {
                              e.stopPropagation();
                              setSelectedSeq(exp.seq);
                            }}
                            aria-pressed={selected?.seq === exp.seq}
                            className={cx("flex w-full min-w-0 items-center rounded-sm text-left font-medium text-foreground pointer-coarse:min-h-11 pointer-coarse:min-w-11", FOCUS_RING)}
                            title={expTitle}
                          >
                            <span className="truncate" title={expTitle}>{expLabel}</span>
                          </button>
                          <div className="truncate text-micro text-muted-foreground" title={expSub}>{expSub}</div>
                        </td>
                        <td className={TD_CLS}><ToneChip tone={exp.category === "policy" ? "warn" : exp.category === "performance" ? "info" : "idle"}>{categoryLabel(exp.category, locale)}</ToneChip></td>
                        {showSpeedupCols && <td className={cx(TD_CLS, "tnum whitespace-nowrap font-mono text-micro text-muted-foreground")}>{formatMetricPair(exp)}</td>}
                        {showSpeedupCols && <td className={cx(TD_CLS, "tnum whitespace-nowrap font-mono")}>{formatSpeedup(exp.speedup)}</td>}
                        {showSpeedupCols && (
                          <td className={cx(TD_CLS, "tnum whitespace-nowrap font-mono font-medium text-success")}>
                            <div>{formatSpeedup(exp.chained_e2e_speedup)}</div>
                            {eta !== null && <div className="text-micro text-warning">{`η ${(eta * 100).toFixed(0)}%`}</div>}
                          </td>
                        )}
                        <td className={TD_CLS} onClick={(e) => e.stopPropagation()}>
                          {fid ? (
                            <div className="inline-flex items-center gap-1">
                              <button type="button" onClick={() => setFeatureFilter(fid)} className={cx("inline-flex max-w-[130px] items-center gap-1 truncate rounded-chip bg-inset px-1.5 py-0.5 font-mono text-micro text-foreground hover:bg-surface-hover pointer-coarse:min-h-11 pointer-coarse:min-w-11 pointer-coarse:px-2.5", FOCUS_RING)} title={fidTitle}>
                                <Network size={10} className="shrink-0 text-info" /><span className="truncate" title={fidTitle}>{fid}</span>
                              </button>
                              <a href={fHref} onClick={(e) => handleHashLinkClick(e, fHref, p.onNavigateHash)} className={cx("inline-flex items-center justify-center rounded text-faint-foreground hover:text-info pointer-coarse:size-11", FOCUS_RING)} aria-label={t("前往能力地图", "Open Feature Map")}><ArrowUpRight size={12} /></a>
                            </div>
                          ) : <span className="text-micro text-faint-foreground">—</span>}
                        </td>
                        <td className={TD_CLS}><ToneChip tone={vTone(exp)}>{vText}</ToneChip></td>
                      </tr>
                    );
                  })}
                </tbody>
              </table>
            </div>
            {selected && <ExperimentDetail exp={selected} featureId={selectedFid} featureTitle={selectedFid ? p.featureLookup.byId.get(selectedFid)?.title ?? null : null} missionId={selected.mission_id ?? p.missionId} onNavigateHash={p.onNavigateHash} />}
          </div>
        )}
      </div>
    </Card>
  );
}

const KpiTile = (p: { label: string; value: string; sub: string; accent?: string }) => (
  <div className={cx(INSET_BOX, "flex min-w-0 flex-col gap-0.5 px-3 py-2")}>
    <span className="truncate text-micro text-muted-foreground" title={p.label}>{p.label}</span>
    <span className={cx("tnum truncate font-mono text-title font-semibold text-foreground", p.accent)} title={p.value}>{p.value}</span>
    <span className="truncate text-micro text-faint-foreground" title={p.sub}>{p.sub}</span>
  </div>
);

function ExperimentDetail(p: { exp: AbExperiment; featureId: string | null; featureTitle: string | null; missionId: number | null; onNavigateHash?: (hash: string) => void }) {
  const { locale, t } = useLocale();
  const { exp } = p;
  const eta = etaConversionOf(exp);
  const maxVal = exp.base_value !== null && exp.cand_value !== null ? Math.max(exp.base_value, exp.cand_value, 0.0001) : null;
  const featureHref = `#/features${p.missionId !== null ? `?mission=${p.missionId}` : ""}`;
  const taskHref = p.missionId !== null && exp.task_id !== null ? `#/missions?mission=${p.missionId}&task=${exp.task_id}` : null;
  const metaLine = `${sourceLabel(exp.source_kind, locale)} · ${categoryLabel(exp.category, locale)} · ${relativeTime(exp.at_ms, locale)}`;
  const stepSpd = formatSpeedup(exp.speedup);
  const amdahlW = exp.e2e_weight !== null ? exp.e2e_weight.toFixed(2) : "—";
  const stepE2e = formatSpeedup(exp.amdahl_e2e_speedup);
  const chainedE2e = formatSpeedup(exp.chained_e2e_speedup);
  return (
    <aside className="flex min-w-0 flex-col gap-2.5 rounded-control border border-surface-border bg-page-canvas/70 p-3 text-caption">
      <div className="flex min-w-0 items-start justify-between gap-2">
        <div className="min-w-0 flex-1">
          <div className="truncate font-semibold text-foreground" title={exp.stage_id ?? exp.title}>{exp.stage_id ?? exp.title}</div>
          <div className="truncate text-micro text-muted-foreground" title={metaLine}>{metaLine}</div>
        </div>
        <ToneChip tone={vTone(exp)}>{verdictLabel(exp.bench_verdict ?? exp.gate_verdict, locale)}</ToneChip>
      </div>
      {exp.title && exp.stage_id && <p className="break-words text-micro text-muted-foreground">{exp.title}</p>}
      {maxVal !== null && exp.base_value !== null && exp.cand_value !== null && (
        <div className="flex flex-col gap-1.5 rounded-control bg-inset p-2 font-mono text-micro">
          {([[t("基线 A", "Base A"), exp.base_value, "bg-muted-foreground"], [t("候选 B", "Cand B"), exp.cand_value, exp.gate_verdict === "accepted" ? "bg-success" : "bg-destructive"]] as const).map(([lbl, val, cls]) => (
            <div key={lbl}>
              <div className="flex justify-between"><span className="text-muted-foreground">{lbl}</span><span className="tnum text-foreground">{val.toFixed(2)}</span></div>
              <div className="mt-0.5 h-1.5 w-full overflow-hidden rounded-full bg-surface-border"><div className={cx("h-full", cls)} style={{ width: `${(val / maxVal) * 100}%` }} /></div>
            </div>
          ))}
        </div>
      )}
      <dl className="grid min-w-0 grid-cols-[auto_minmax(0,1fr)] gap-x-3 gap-y-1 font-mono text-micro">
        <dt className="text-faint-foreground">{t("单步加速", "Step speedup")}</dt><dd className="tnum truncate text-right text-foreground" title={stepSpd}>{stepSpd}</dd>
        <dt className="text-faint-foreground">{t("Amdahl 权重", "Amdahl weight")}</dt><dd className="tnum truncate text-right text-foreground" title={amdahlW}>{amdahlW}</dd>
        <dt className="text-faint-foreground">{t("单步 E2E", "Step E2E")}</dt><dd className="tnum truncate text-right text-foreground" title={stepE2e}>{stepE2e}</dd>
        <dt className="text-faint-foreground">{t("累积 E2E", "Chained E2E")}</dt><dd className="tnum truncate text-right font-semibold text-success" title={chainedE2e}>{chainedE2e}</dd>
        {exp.anchor_ref && <><dt className="text-faint-foreground">{t("裸锚对账", "Bare anchor")}</dt><dd className="tnum truncate text-right text-warning" title={exp.anchor_ref}>{exp.anchor_ref}{eta !== null ? ` (η ${(eta * 100).toFixed(0)}%)` : ""}</dd></>}
        {exp.candidate && <><dt className="text-faint-foreground">{t("候选提交", "Commit")}</dt><dd className="inline-flex min-w-0 items-center justify-end gap-1 text-foreground" title={exp.candidate}><GitCommitHorizontal size={11} className="shrink-0" /><span className="truncate" title={exp.candidate}>{exp.candidate}</span></dd></>}
      </dl>
      <div className="mt-auto flex flex-wrap gap-2 border-t border-surface-border pt-2">
        {p.featureId && (
          <a href={featureHref} onClick={(e) => handleHashLinkClick(e, featureHref, p.onNavigateHash)} className={cx("inline-flex max-w-full items-center gap-1 truncate rounded-control bg-info-tint px-2 py-1 text-micro font-medium text-info hover:underline pointer-coarse:min-h-11 pointer-coarse:min-w-11", FOCUS_RING)} title={p.featureTitle ?? p.featureId}>
            <Network size={11} className="shrink-0" /><span className="truncate" title={p.featureTitle ?? p.featureId}>{p.featureId}</span><ArrowUpRight size={11} className="shrink-0" />
          </a>
        )}
        {taskHref && (
          <a href={taskHref} onClick={(e) => handleHashLinkClick(e, taskHref, p.onNavigateHash)} className={cx("inline-flex items-center gap-1 rounded-control bg-inset px-2 py-1 text-micro font-medium text-foreground hover:bg-surface-hover pointer-coarse:min-h-11 pointer-coarse:min-w-11", FOCUS_RING)}>
            {t(`任务 #${exp.task_id}`, `Task #${exp.task_id}`)}<ArrowUpRight size={11} />
          </a>
        )}
      </div>
    </aside>
  );
}
