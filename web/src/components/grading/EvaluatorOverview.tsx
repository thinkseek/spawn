import { Activity, ArrowUpRight, Compass, Gauge, GitBranch, GitCompare, Layers, MessageSquareText, Scale, ShieldCheck, Sparkles, Trophy } from "lucide-react";

import { formatPct } from "../../format.ts";
import {
  formatBpsPercent,
  formatMicroUsd,
  gradeTone,
  type EvaluationAttribution,
  type EvaluationCounterfactual,
  type EvaluationFunnel,
  type EvaluationMissionSummary,
  type EvaluationPillars,
  type EvaluationProofChain,
  type GradingCatalog,
  type RecommendedFit,
  type RsiDiagnosticItem,
} from "../../grading.ts";
import { openMasterWithContext } from "../../masterContext.ts";
import { formatWindowSince } from "../../systemFriction.ts";
import { Badge } from "../ui/badge";
import { Ago, Card, CardHeader, FOCUS_RING, TD_CLS, TH_CLS, cx, trKey, useLocale } from "../ui";

const FIT_LABELS: Record<RecommendedFit, [string, string, "success" | "info" | "warning" | "danger" | "purple" | "neutral"]> = {
  interactive_fast: ["交互极速主力", "Interactive fast", "success"],
  mainline_reliable: ["主线稳健主力", "Mainline reliable", "info"],
  async_batch_only: ["仅限后台/批量", "Async / batch only", "warning"],
  l3_frontier: ["L3 顶层攻坚", "L3 frontier", "purple"],
  degraded_review: ["偏弱 · 建议降级", "Degraded · review", "danger"],
  needs_evidence: ["缺实证样本", "Needs evidence", "neutral"],
  inactive: ["未启用", "Inactive", "neutral"],
};

const GRADE_COPY = {
  healthy: ["系统健康", "Healthy", "success", "text-success"],
  degraded: ["存在短板 · 建议 RSI 升级", "Degraded · RSI advised", "warning", "text-warning"],
  cold_start: ["冷启动积累中", "Cold-start", "info", "text-info"],
} as const;

const BLAME_LABELS: Record<string, [string, string]> = {
  router_misclassification: ["路由误判", "Router misclass"],
  model_capability_or_speed: ["模型能力/慢速", "Model / speed"],
  harness_compat: ["Harness 兼容", "Harness compat"],
  system_friction: ["基建摩擦", "System friction"],
  none: ["无明显短板", "None"],
};

function deriveDiagnostics(catalog: GradingCatalog): RsiDiagnosticItem[] {
  const ev = catalog.evaluation;
  if (!ev) return [];
  if (ev.rsi_diagnostics.length > 0) return ev.rsi_diagnostics;
  const out: RsiDiagnosticItem[] = [];
  for (const r of ev.model_harness_leaderboard) {
    if (r.state === "active" && r.evidence_sufficient && ((r.clean_pass_bps ?? 10_000) < 7_500 || r.timeout_samples >= 2)) {
      out.push({
        id: `model-health:${r.preset_id}`, severity: "high",
        category: r.timeout_samples >= 2 ? "model_harness_timeout" : "low_clean_pass",
        blame_bucket: "model_capability_or_speed", target: r.preset_id, expected_score_gain: 12,
        finding: `${r.preset_id} (${r.harness}/${r.model}) CleanPass ${formatBpsPercent(r.clean_pass_bps)}, timeouts ${r.timeout_samples}`,
        recommended_action: "Restrict to async-only, switch harness, or disable preset",
        rsi_command: `spawn grade disable ${r.preset_id}`,
      });
    }
  }
  for (const c of ev.scenario_matrix) {
    if (c.urgency === "interactive" && !c.within_sla) {
      out.push({
        id: `sla-breach:${c.difficulty}:interactive`, severity: "high", category: "scenario_sla_risk",
        blame_bucket: "model_capability_or_speed", target: `${c.difficulty.toUpperCase()} 交互`, expected_score_gain: 8,
        finding: `${c.difficulty.toUpperCase()} interactive -> ${c.selected_preset_id ?? "none"} (${c.expected_secs ?? "—"}s > SLA ${c.sla_secs ?? "—"}s)`,
        recommended_action: "Add a faster interactive model × harness or relieve queue",
        rsi_command: `spawn grade route --difficulty ${c.difficulty} --urgency interactive --json`,
      });
    }
  }
  if (ev.system_score.evidence_coverage_score < 50) {
    out.push({
      id: "cold-start:evidence-coverage", severity: "medium", category: "cold_start_gap",
      blame_bucket: "router_misclassification", target: "active_pool", expected_score_gain: 6,
      finding: `Empirical evidence covers ${ev.system_score.evidence_coverage_score}% of active presets`,
      recommended_action: "Run upkeep/reprobe to collect real CleanPass & p80 samples",
      rsi_command: "spawn grade upkeep --apply --json",
    });
  }
  const top = catalog.systemFriction.top[0];
  if (top && top.incidents >= 3) {
    out.push({
      id: `friction:${top.bucket}`, severity: "medium", category: "system_friction",
      blame_bucket: "system_friction", target: top.bucket, expected_score_gain: 7,
      finding: `${top.bucket}: ${top.incidents} incidents (${top.wasted_secs}s wasted)`,
      recommended_action: "Fix this friction bucket in the next RSI repair cycle",
      rsi_command: "spawn scorecard --json",
    });
  }
  return out;
}

const PILLAR_LABELS: Record<EvaluationPillars["weakest_pillar"], [string, string]> = { performance: ["性能", "Performance"], stability: ["稳定性", "Stability"], resource: ["资源利用率", "Resource Utilization"] };
const STAGE_LABELS: Record<string, [string, string]> = { queue: ["排队", "queue"], prep: ["准备", "prep"], exec: ["执行", "exec"], verify: ["验证", "verify"] };
const WATERFALL_STAGES = ["queue", "prep", "exec", "verify"] as const;
const fmtSecs = (s: number) => `${Number.isInteger(s) ? s : s.toFixed(1)}s`;
const quotaKey = (q: EvaluationPillars["resource"]["local_quotas"][number]) =>
  `${q.account_fp || q.account_label}|${q.engine}|${q.profile}|${q.family}`;
const dedupeQuotas = (quotas: EvaluationPillars["resource"]["local_quotas"]) => {
  const map = new Map<string, (typeof quotas)[number]>();
  for (const q of quotas) {
    const k = quotaKey(q), prev = map.get(k);
    const qPct = q.remaining_pct ?? Infinity, pPct = prev?.remaining_pct ?? Infinity;
    const qR = q.reset_at_ms && q.reset_at_ms > 0 ? q.reset_at_ms : Infinity;
    const pR = prev?.reset_at_ms && prev.reset_at_ms > 0 ? prev.reset_at_ms : Infinity;
    if (!prev || qPct < pPct || (qPct === pPct && qR < pR)) map.set(k, q);
  }
  return [...map.values()];
};

function ThreePillarCard({ pillars }: { pillars: EvaluationPillars }) {
  const { t } = useLocale();
  const { performance: perf, stability: stab, resource: res, rsi_mode, weakest_pillar } = pillars;
  const isFloor = rsi_mode === "floor_raising";
  const [weakZh, weakEn] = PILLAR_LABELS[weakest_pillar];
  const weakNote = t(`最弱柱：${weakZh}`, `Weakest: ${weakEn}`);
  const wfDenom = perf.total_p50_secs > 0 ? perf.total_p50_secs : WATERFALL_STAGES.reduce((acc, k) => acc + perf.waterfall[k].p50_secs, 0);
  const domLabel = Object.hasOwn(STAGE_LABELS, perf.dominant_stage) ? t(...STAGE_LABELS[perf.dominant_stage]) : perf.dominant_stage;
  const quotas = dedupeQuotas(res.local_quotas);
  const boxCls = (id: EvaluationPillars["weakest_pillar"]) =>
    cx("flex min-w-0 flex-col gap-2.5 rounded-md border p-3", weakest_pillar === id ? "border-warning/60 bg-warning/5" : "border-surface-border bg-inset/40");
  const headRow = (id: EvaluationPillars["weakest_pillar"], score: number) => (
    <div className="flex min-w-0 items-center justify-between gap-2">
      <div className="flex min-w-0 items-center gap-1.5">
        <span className="truncate text-label font-semibold text-foreground" title={t(...PILLAR_LABELS[id])}>{t(...PILLAR_LABELS[id])}</span>
        {weakest_pillar === id && <Badge tone="warning">{t("短板", "Weakest")}</Badge>}
      </div>
      <span className="tnum shrink-0 font-mono text-title font-semibold text-foreground">{score}<span className="text-micro font-normal text-faint-foreground">/100</span></span>
    </div>
  );
  const metricGrid = (cells: ReadonlyArray<[string, string]>) => (
    <div className="grid grid-cols-2 gap-1.5">
      {cells.map(([label, value]) => (
        <div key={label} className="min-w-0 rounded border border-surface-border bg-surface/60 px-2 py-1.5">
          <div className="truncate text-micro text-muted-foreground" title={label}>{label}</div>
          <div className="tnum truncate font-mono text-caption font-semibold text-foreground" title={value}>{value}</div>
        </div>
      ))}
    </div>
  );
  const stabCells: Array<[string, string]> = [
    [t("首轮净通过", "CleanPass"), formatPct(stab.clean_first_pass_pct)],
    [t("摩擦税", "Friction tax"), formatBpsPercent(stab.infra_friction_tax_bps)],
    [t("24h 摩擦事件", "Incidents 24h"), String(stab.friction_incidents_24h)],
    [t("健康节点", "Healthy nodes"), `${stab.healthy_nodes}/${stab.total_nodes}`],
    [t("宿主故障计数", "Host strikes"), String(stab.active_host_fault_strikes)],
    [t("漂移预设", "Drifted presets"), String(stab.drifted_presets)],
  ];
  const resCells: Array<[string, string]> = [
    [t("有效产出", "Goodput"), formatPct(res.goodput_pct)],
    [t("L3 超配", "L3 overspend"), formatPct(res.l3_overspend_pct)],
    [t("集群 CPU", "Fleet CPU"), formatPct(res.fleet_cpu_pct)],
    [t("集群内存", "Fleet mem"), formatPct(res.fleet_mem_used_pct)],
    [t("配额余量", "Quota headroom"), formatPct(res.quota_headroom_pct)],
    [t("临期未用桶", "Near-expiry"), String(res.near_expiry_unused_buckets)],
  ];
  return (
    <Card>
      <CardHeader
        icon={<Layers size={14} />}
        title={<span>{t("三柱白盒系统评估", "Three-Pillar White-Box Evaluator")}</span>}
        meta={<><Badge tone={isFloor ? "warning" : "success"}>{isFloor ? t("短板补强", "Floor-raising") : t("提上限", "Ceiling-raising")}</Badge><span className="min-w-0 truncate text-caption text-muted-foreground" title={weakNote}>{weakNote}</span></>}
      />
      <div className="grid grid-cols-1 gap-3 p-4 md:grid-cols-3">
        <div className={boxCls("performance")}>
          {headRow("performance", perf.score)}
          <div className="space-y-1.5">
            {WATERFALL_STAGES.map((k) => {
              const st = perf.waterfall[k], share = wfDenom > 0 ? (st.p50_secs / wfDenom) * 100 : 0, isDom = perf.dominant_stage === k, lbl = t(...STAGE_LABELS[k]);
              return (
                <div key={k} className="min-w-0 space-y-0.5">
                  <div className="flex min-w-0 flex-wrap items-center justify-between gap-x-2 gap-y-0.5 text-micro">
                    <span className={cx("truncate", isDom ? "font-semibold text-warning" : "text-muted-foreground")} title={lbl}>{lbl}</span>
                    <span className="tnum shrink-0 font-mono text-foreground">{fmtSecs(st.p50_secs)}/{fmtSecs(st.p90_secs)} · {Math.round(share)}%</span>
                  </div>
                  <div className="h-1 w-full overflow-hidden rounded-full bg-inset"><div className={cx("h-full rounded-full", isDom ? "bg-warning" : "bg-info")} style={{ width: `${Math.max(0, Math.min(100, share))}%` }} /></div>
                </div>
              );
            })}
          </div>
          <div className="tnum flex flex-wrap items-center justify-between gap-x-2 gap-y-1 border-t border-surface-border pt-2 text-micro text-muted-foreground">
            <span>{t(`总计 ${fmtSecs(perf.total_p50_secs)}/${fmtSecs(perf.total_p90_secs)} · n=${perf.samples}`, `Total ${fmtSecs(perf.total_p50_secs)}/${fmtSecs(perf.total_p90_secs)} · n=${perf.samples}`)}</span>
            <span>{t(`瓶颈 ${domLabel} ${formatPct(perf.dominant_share_pct)}`, `Dom ${domLabel} ${formatPct(perf.dominant_share_pct)}`)}</span>
          </div>
          {perf.ceiling_target && (
            <p className="max-w-[65ch] truncate rounded border border-surface-border bg-surface/60 px-2 py-1 text-micro text-muted-foreground" title={`${perf.ceiling_target.label} (${fmtSecs(perf.ceiling_target.current_p90_secs)} → ${fmtSecs(perf.ceiling_target.target_p90_secs)})`}>{perf.ceiling_target.label}</p>
          )}
          {perf.calibration && (
            <p className="tnum truncate text-micro text-faint-foreground" title={`${perf.calibration.curve} · ${perf.calibration.difficulty.toUpperCase()}/${perf.calibration.urgency} · eff ${fmtSecs(perf.calibration.effective_p90_secs)} · T=${fmtSecs(perf.calibration.comfort_p90_secs)} · H=${fmtSecs(perf.calibration.half_scale_secs)}`}>
              {t(
                `校准 ${perf.calibration.difficulty.toUpperCase()}/${perf.calibration.urgency} · 有效 ${fmtSecs(perf.calibration.effective_p90_secs)}${perf.calibration.gate_wait_p90_secs !== null || perf.calibration.gate_exec_p90_secs !== null ? ` (门禁等 ${fmtOptSecs(perf.calibration.gate_wait_p90_secs)} / 执行 ${fmtOptSecs(perf.calibration.gate_exec_p90_secs)})` : ""}`,
                `Cal ${perf.calibration.difficulty.toUpperCase()}/${perf.calibration.urgency} · eff ${fmtSecs(perf.calibration.effective_p90_secs)}${perf.calibration.gate_wait_p90_secs !== null || perf.calibration.gate_exec_p90_secs !== null ? ` (wait ${fmtOptSecs(perf.calibration.gate_wait_p90_secs)} / exec ${fmtOptSecs(perf.calibration.gate_exec_p90_secs)})` : ""}`,
              )}
            </p>
          )}
        </div>
        <div className={boxCls("stability")}>{headRow("stability", stab.score)}{metricGrid(stabCells)}</div>
        <div className={boxCls("resource")}>
          {headRow("resource", res.score)}
          {metricGrid(resCells)}
          {quotas.length > 0 && (
            <ul className="space-y-1 border-t border-surface-border pt-2">
              {quotas.map((q) => {
                const name = [q.engine, q.profile].filter(Boolean).join("/") || q.account_label || q.account_fp;
                const full = [q.account_label || q.account_fp, name, q.family].filter(Boolean).join(" · ");
                return (
                  <li key={quotaKey(q)} className="flex min-w-0 items-center justify-between gap-2 text-micro">
                    <span className="min-w-0 truncate font-mono text-muted-foreground" title={full}>{q.family ? `${name} · ${q.family}` : name}</span>
                    <span className="tnum flex shrink-0 items-center gap-1.5 font-mono text-foreground">{formatPct(q.remaining_pct)}{q.reset_at_ms !== null && q.reset_at_ms > 0 && <Ago ms={q.reset_at_ms} className="text-faint-foreground" />}</span>
                  </li>
                );
              })}
            </ul>
          )}
        </div>
      </div>
    </Card>
  );
}

const fmtOptSecs = (s: number | null) => (s === null ? "—" : fmtSecs(s));
const fmtWasted = (s: number | null) => (s === null ? "" : ` · ${fmtSecs(s)}`);

const FUNNEL_STAGE_ROWS: ReadonlyArray<[keyof Omit<EvaluationFunnel, "window_since_ms" | "sample_tasks">, string, string, boolean]> = [
  ["queue_wait_s", "排队等待", "Queue wait", false],
  ["agent_exec_s", "代理执行", "Agent exec", false],
  ["gate_wait_s", "门禁等待", "Gate wait", true],
  ["gate_exec_s", "门禁执行", "Gate exec", true],
  ["land_lag_s", "落地延迟", "Land lag", false],
  ["total_cycle_s", "端到端周期", "Total cycle", false],
];

const QUALITY_CAUSE_LABELS: ReadonlyArray<[keyof EvaluationAttribution["quality_rejections"]["by_cause"], string, string]> = [
  ["fmt", "格式", "fmt"],
  ["clippy", "Clippy", "clippy"],
  ["tsc", "TSC", "tsc"],
  ["test", "测试", "test"],
  ["merge_conflict", "冲突", "conflict"],
  ["other", "其他", "other"],
];

const TTL_BADGE: Record<string, [string, string, "success" | "warning" | "danger" | "neutral"]> = {
  fresh: ["新鲜", "Fresh", "success"],
  rollback_grace: ["回滚宽限", "Rollback grace", "warning"],
  expired: ["已过期", "Expired", "danger"],
  missing_timestamp: ["缺时间戳", "Missing ts", "danger"],
};

function ProofChainCard({ proofChain }: { proofChain: EvaluationProofChain }) {
  const { t } = useLocale();
  const okTone = proofChain.cairn_verified_ok === true ? "success" : proofChain.cairn_verified_ok === false ? "danger" : "neutral";
  const okLabel = proofChain.cairn_verified_ok === true ? t("已验真", "Verified") : proofChain.cairn_verified_ok === false ? t("验真失败", "Failed") : t("未上报", "Unreported");
  const ttlKey = proofChain.baseline_ttl_state ?? "";
  const ttlMeta = Object.hasOwn(TTL_BADGE, ttlKey) ? TTL_BADGE[ttlKey] : null;
  const truth = proofChain.feature_truth_counts;
  const cairnVal =
    proofChain.cairn_kernels_verified !== null && proofChain.cairn_kernels_total !== null
      ? `${proofChain.cairn_kernels_verified}/${proofChain.cairn_kernels_total}`
      : "—";
  const mainSub =
    proofChain.main_red_gate_events !== null && proofChain.gate_verdicts_total !== null
      ? t(`${proofChain.main_red_gate_events}/${proofChain.gate_verdicts_total} 红灯`, `${proofChain.main_red_gate_events}/${proofChain.gate_verdicts_total} red`)
      : t("暂无门禁样本", "No gate verdicts");
  return (
    <Card data-testid="evaluator-proof-chain">
      <CardHeader
        icon={<ShieldCheck size={14} />}
        title={<span>{t("证明链健康 (v2.1)", "Proof Chain Health (v2.1)")}</span>}
        meta={<Badge tone={okTone}>{okLabel}</Badge>}
      />
      <div className="grid grid-cols-2 gap-2.5 p-4 lg:grid-cols-4">
        <div className="min-w-0 rounded-md border border-surface-border bg-inset/40 px-3 py-2">
          <div className="text-micro text-muted-foreground">{t("Cairn 内核", "Cairn kernels")}</div>
          <div className="tnum font-mono text-title font-semibold text-foreground">{cairnVal}</div>
          <div className="text-micro text-faint-foreground">{okLabel}</div>
        </div>
        <div className="min-w-0 rounded-md border border-surface-border bg-inset/40 px-3 py-2">
          <div className="text-micro text-muted-foreground">{t("特性单真值", "Feature truth")}</div>
          <div className="tnum truncate font-mono text-caption font-semibold text-foreground">
            {truth ? `live ${truth.live} · ver ${truth.verified}` : "—"}
          </div>
          <div className="tnum truncate text-micro text-faint-foreground">
            {truth
              ? t(
                  `未证 ${truth.unproven} · 漂移 ${truth.unverified_live_drift} · 未定义 ${truth.undefined}${proofChain.feature_missions !== null ? ` (${proofChain.feature_missions} 项目)` : ""}`,
                  `unp ${truth.unproven} · drift ${truth.unverified_live_drift} · undef ${truth.undefined}${proofChain.feature_missions !== null ? ` (${proofChain.feature_missions}m)` : ""}`,
                )
              : t("暂无快照", "No snapshot")}
          </div>
        </div>
        <div className="min-w-0 rounded-md border border-surface-border bg-inset/40 px-3 py-2">
          <div className="text-micro text-muted-foreground">{t("主干绿灯率", "Main green ratio")}</div>
          <div className="tnum font-mono text-title font-semibold text-foreground">{formatBpsPercent(proofChain.main_green_ratio_bps)}</div>
          <div className="tnum text-micro text-faint-foreground">{mainSub}</div>
        </div>
        <div className="min-w-0 rounded-md border border-surface-border bg-inset/40 px-3 py-2">
          <div className="text-micro text-muted-foreground">{t("基线 TTL", "Baseline TTL")}</div>
          <div className="pt-1">
            {ttlMeta ? (
              <Badge tone={ttlMeta[2]}>{t(ttlMeta[0], ttlMeta[1])}</Badge>
            ) : (
              <span className="font-mono text-caption text-faint-foreground">{proofChain.baseline_ttl_state ?? "—"}</span>
            )}
          </div>
        </div>
      </div>
    </Card>
  );
}

function FunnelAndAttributionCard({
  funnel,
  attribution,
}: {
  funnel?: EvaluationFunnel;
  attribution?: EvaluationAttribution;
}) {
  const { locale, t } = useLocale();
  if (!funnel && !attribution) return null;
  const winText = formatWindowSince(funnel?.window_since_ms ?? attribution?.window_since_ms ?? null, locale);
  const gridCls = funnel && attribution ? "grid grid-cols-1 gap-4 p-4 lg:grid-cols-2" : "grid grid-cols-1 gap-4 p-4";
  return (
    <Card data-testid="evaluator-funnel-attribution">
      <CardHeader
        icon={<Activity size={14} />}
        title={<span>{t("漏斗延迟与失败归因 (v2.1)", "Funnel Latency & Failure Attribution (v2.1)")}</span>}
        meta={<span className="tnum text-caption text-muted-foreground">{winText ? t(`窗口 ${winText}`, `Window ${winText}`) : t("实时窗口", "Live window")}</span>}
      />
      <div className={gridCls}>
        {funnel && (
          <div className="min-w-0 space-y-2">
            <div className="flex items-center justify-between gap-2">
              <span className="text-label font-semibold text-foreground">{t("阶段延迟分位", "Stage latency percentiles")}</span>
              <Badge tone="neutral">{t(`样本 n=${funnel.sample_tasks}`, `n=${funnel.sample_tasks}`)}</Badge>
            </div>
            <div className="overflow-x-auto rounded-md border border-surface-border">
              <table className="tnum w-full min-w-[340px] border-collapse text-left text-caption">
                <thead>
                  <tr className="border-b border-surface-border bg-inset/30">
                    <th className={TH_CLS}>{t("阶段", "Stage")}</th>
                    <th className={cx(TH_CLS, "text-right")}>P50</th>
                    <th className={cx(TH_CLS, "text-right")}>P95</th>
                    <th className={cx(TH_CLS, "text-right")}>P99</th>
                    <th className={cx(TH_CLS, "text-right")}>n</th>
                  </tr>
                </thead>
                <tbody className="divide-y divide-surface-border">
                  {FUNNEL_STAGE_ROWS.map(([key, zh, en, highlight]) => {
                    const st = funnel[key];
                    return (
                      <tr key={key} className={highlight ? "bg-info/5" : undefined}>
                        <td className={cx(TD_CLS, "whitespace-nowrap")}>
                          <span className={highlight ? "font-semibold text-foreground" : "text-muted-foreground"}>{t(zh, en)}</span>
                        </td>
                        <td className={cx(TD_CLS, "text-right font-mono")}>{fmtOptSecs(st.p50_secs)}</td>
                        <td className={cx(TD_CLS, "text-right font-mono")}>{fmtOptSecs(st.p95_secs)}</td>
                        <td className={cx(TD_CLS, "text-right font-mono")}>{fmtOptSecs(st.p99_secs)}</td>
                        <td className={cx(TD_CLS, "text-right font-mono text-faint-foreground")}>{st.n}</td>
                      </tr>
                    );
                  })}
                </tbody>
              </table>
            </div>
          </div>
        )}
        {attribution && (
          <div className="min-w-0 space-y-2.5">
            <div className="flex flex-wrap items-center justify-between gap-2">
              <span className="text-label font-semibold text-foreground">{t("门禁与质量归因", "Gate & quality attribution")}</span>
              <span className="tnum font-mono text-micro text-muted-foreground">
                {t(
                  `首过 ${formatBpsPercent(attribution.first_pass_land_rate_bps)} (${attribution.first_pass_landed_tasks}/${attribution.landed_tasks}) · 返工比 ${attribution.rework_ratio === null ? "—" : attribution.rework_ratio.toFixed(2)}`,
                  `1st-pass ${formatBpsPercent(attribution.first_pass_land_rate_bps)} (${attribution.first_pass_landed_tasks}/${attribution.landed_tasks}) · rework ${attribution.rework_ratio === null ? "—" : attribution.rework_ratio.toFixed(2)}`,
                )}
              </span>
            </div>
            <div className="grid grid-cols-1 gap-2 sm:grid-cols-3">
              <div className="min-w-0 rounded-md border border-surface-border bg-inset/40 px-2.5 py-2">
                <div className="text-micro text-muted-foreground">{t("门禁中止", "Gate aborts")}</div>
                <div className="tnum font-mono text-caption font-semibold text-foreground">{`${attribution.gate_aborts.total}${fmtWasted(attribution.gate_aborts.wasted_secs)}`}</div>
              </div>
              <div className="min-w-0 rounded-md border border-surface-border bg-inset/40 px-2.5 py-2">
                <div className="text-micro text-muted-foreground">{t("宿主故障", "Host faults")}</div>
                <div className="tnum font-mono text-caption font-semibold text-foreground">{`${attribution.gate_host_faults.total}${fmtWasted(attribution.gate_host_faults.wasted_secs)}`}</div>
              </div>
              <div className="min-w-0 rounded-md border border-surface-border bg-inset/40 px-2.5 py-2">
                <div className="text-micro text-muted-foreground">{t("质量拒收", "Quality rejects")}</div>
                <div className="tnum font-mono text-caption font-semibold text-foreground">{`${attribution.quality_rejections.total}${fmtWasted(attribution.quality_rejections.wasted_secs)}`}</div>
              </div>
            </div>
            <div className="flex flex-wrap gap-1.5">
              {QUALITY_CAUSE_LABELS.map(([key, zh, en]) => {
                const c = attribution.quality_rejections.by_cause[key];
                return (
                  <Badge key={key} tone={c.count > 0 ? "warning" : "neutral"}>
                    {`${t(zh, en)}:${c.count}`}
                  </Badge>
                );
              })}
            </div>
            {(attribution.gate_aborts.by_scenario_exit_code.length > 0 || attribution.gate_host_faults.by_reason.length > 0) && (
              <div className="flex flex-wrap gap-1.5 text-micro">
                {attribution.gate_aborts.by_scenario_exit_code.slice(0, 4).map((r, idx) => (
                  <Badge key={`ab-${idx}-${r.scenario ?? "none"}-${r.exit_code ?? "na"}`} tone="danger">
                    {`${r.scenario ?? "unknown"} (${r.exit_code !== null ? `exit ${r.exit_code}` : "—"}) ×${r.count}`}
                  </Badge>
                ))}
                {attribution.gate_host_faults.by_reason.slice(0, 4).map((r) => (
                  <Badge key={`hf-${r.reason}`} tone="warning">{`${r.reason} ×${r.count}`}</Badge>
                ))}
              </div>
            )}
          </div>
        )}
      </div>
    </Card>
  );
}

function CounterfactualCard({ counterfactual }: { counterfactual: EvaluationCounterfactual }) {
  const { t } = useLocale();
  const bestEntries = (["l1", "l2", "l3"] as const)
    .map((g) => (counterfactual.best_eligible[g] ? { grade: g, best: counterfactual.best_eligible[g]! } : null))
    .filter((x): x is { grade: "l1" | "l2" | "l3"; best: NonNullable<EvaluationCounterfactual["best_eligible"]["l1"]> } => x !== null);
  return (
    <Card data-testid="evaluator-counterfactual">
      <CardHeader
        icon={<Scale size={14} />}
        title={<span>{t("反事实与遗憾值 (v2.1)", "Counterfactual & Regret (v2.1)")}</span>}
        meta={
          <span className="tnum text-caption text-muted-foreground">
            {t(
              `${counterfactual.rows.length}/${counterfactual.rows_total} 切片 · 实证阈值 ≥${counterfactual.min_evidence_samples}${counterfactual.truncated ? " · 已截断" : ""}`,
              `${counterfactual.rows.length}/${counterfactual.rows_total} slices · min n≥${counterfactual.min_evidence_samples}${counterfactual.truncated ? " · truncated" : ""}`,
            )}
          </span>
        }
      />
      <div className="space-y-3 p-4">
        {bestEntries.length > 0 && (
          <div className="flex flex-wrap gap-2">
            {bestEntries.map(({ grade, best }) => (
              <div key={grade} className="tnum flex min-w-0 flex-wrap items-center gap-1.5 rounded-md border border-surface-border bg-inset/40 px-2.5 py-1 text-micro">
                <Badge tone={gradeTone(grade)}>{grade.toUpperCase()}</Badge>
                {best.cost_preset_id && (
                  <span className="font-mono text-foreground">{`${t("最低价", "Best $")} ${best.cost_preset_id}${best.cash_micro_usd_per_landed !== null ? ` (${formatMicroUsd(best.cash_micro_usd_per_landed)})` : ""}`}</span>
                )}
                {best.latency_preset_id && (
                  <span className="font-mono text-muted-foreground">{`${t("最快", "Fastest")} ${best.latency_preset_id}${best.p80_duration_secs !== null ? ` (${fmtSecs(best.p80_duration_secs)})` : ""}`}</span>
                )}
              </div>
            ))}
          </div>
        )}
        {counterfactual.rows.length === 0 ? (
          <p className="text-caption text-muted-foreground">{t("暂无可评估的反事实切片。", "No counterfactual preset slices yet.")}</p>
        ) : (
          <div className="overflow-x-auto rounded-md border border-surface-border">
            <table className="tnum w-full min-w-[740px] border-collapse text-left text-caption">
              <thead>
                <tr className="border-b border-surface-border bg-inset/30">
                  <th className={TH_CLS}>{t("预设 / 难度", "Preset / Diff")}</th>
                  <th className={cx(TH_CLS, "text-right")}>{t("首过净率", "1st-pass")}</th>
                  <th className={cx(TH_CLS, "text-right")}>{t("返工后落地", "Post-revise")}</th>
                  <th className={cx(TH_CLS, "text-right")}>{t("P80 时长", "P80 dur")}</th>
                  <th className={cx(TH_CLS, "text-right")}>{t("单任务成本", "$ / landed")}</th>
                  <th className={cx(TH_CLS, "text-right")}>{t("成本遗憾", "$ regret")}</th>
                  <th className={cx(TH_CLS, "text-right")}>{t("延迟遗憾", "Latency regret")}</th>
                  <th className={cx(TH_CLS, "text-right")}>{t("Canary", "Canary")}</th>
                </tr>
              </thead>
              <tbody className="divide-y divide-surface-border">
                {counterfactual.rows.map((row) => (
                  <tr key={`${row.preset_id}-${row.difficulty}`} className="hover:bg-surface-hover/40">
                    <td className={TD_CLS}>
                      <div className="flex flex-wrap items-center gap-1.5">
                        <span className="font-mono font-semibold text-foreground">{row.preset_id}</span>
                        <Badge tone={gradeTone(row.difficulty)}>{row.difficulty.toUpperCase()}</Badge>
                        {row.eligible_empirical && <Badge tone="success">{t("实证可选", "Empirical")}</Badge>}
                      </div>
                    </td>
                    <td className={cx(TD_CLS, "text-right font-mono")}>{formatBpsPercent(row.clean_first_pass_bps)}</td>
                    <td className={cx(TD_CLS, "text-right font-mono")}>{row.revised_samples > 0 ? `${formatBpsPercent(row.post_revise_land_bps)} (${row.post_revise_landed_samples}/${row.revised_samples})` : "—"}</td>
                    <td className={cx(TD_CLS, "text-right font-mono")}>{fmtOptSecs(row.p80_duration_secs)}</td>
                    <td className={cx(TD_CLS, "text-right font-mono")} title={row.tokens_per_landed !== null ? `${row.tokens_per_landed.toLocaleString()} tok/landed` : undefined}>{row.cash_micro_usd_per_landed !== null ? formatMicroUsd(row.cash_micro_usd_per_landed) : "—"}</td>
                    <td className={cx(TD_CLS, "text-right font-mono", row.cost_regret_micro_usd !== null && row.cost_regret_micro_usd > 0 ? "text-warning" : "text-muted-foreground")}>
                      {row.cost_regret_micro_usd !== null ? `+${formatMicroUsd(row.cost_regret_micro_usd)}` : "—"}
                    </td>
                    <td className={cx(TD_CLS, "text-right font-mono", row.latency_regret_secs !== null && row.latency_regret_secs > 0 ? "text-warning" : "text-muted-foreground")}>
                      {row.latency_regret_secs !== null ? `+${fmtSecs(row.latency_regret_secs)}` : "—"}
                    </td>
                    <td className={cx(TD_CLS, "text-right font-mono text-faint-foreground")}>{row.canary_progress}</td>
                  </tr>
                ))}
              </tbody>
            </table>
          </div>
        )}
      </div>
    </Card>
  );
}

function MissionsSummaryCard({ missions }: { missions: EvaluationMissionSummary[] }) {
  const { t } = useLocale();
  return (
    <Card data-testid="evaluator-missions-summary">
      <CardHeader
        icon={<GitBranch size={14} />}
        title={<span>{t("多项目白盒对比", "Per-Mission Breakdown")}</span>}
        meta={
          <span className="tnum text-caption text-muted-foreground">
            {t(
              `${missions.length} 个项目 · 首过率分母=窗口内已落地任务`,
              `${missions.length} mission(s) · first-pass over landed tasks`,
            )}
          </span>
        }
      />
      <div className="overflow-x-auto">
        <table className="tnum w-full min-w-[520px] border-collapse text-left text-caption">
          <thead>
            <tr className="border-b border-surface-border bg-inset/30">
              <th className={TH_CLS}>{t("项目 / 仓库", "Mission / Repo")}</th>
              <th className={cx(TH_CLS, "text-right")}>{t("已落地", "Landed")}</th>
              <th className={cx(TH_CLS, "text-right")}>{t("首过率", "First-pass")}</th>
              <th className={cx(TH_CLS, "text-right")}>{t("门禁等待 P50", "Gate wait P50")}</th>
              <th className={cx(TH_CLS, "text-right")}>{t("活跃任务", "Active")}</th>
            </tr>
          </thead>
          <tbody className="divide-y divide-surface-border">
            {missions.map((m) => (
              <tr key={m.mission_id} className="hover:bg-surface-hover/40">
                <td className={TD_CLS}>
                  <div className="flex min-w-0 items-center gap-2">
                    <span className="shrink-0 font-mono text-micro text-faint-foreground">{`#${m.mission_id}`}</span>
                    <span className="min-w-0 truncate font-mono font-semibold text-foreground" title={m.repo}>{m.repo}</span>
                  </div>
                </td>
                <td className={cx(TD_CLS, "text-right font-mono")}>{m.landed}</td>
                <td className={cx(TD_CLS, "text-right font-mono font-semibold")}>{formatBpsPercent(m.first_pass_bps)}</td>
                <td className={cx(TD_CLS, "text-right font-mono")}>{fmtOptSecs(m.gate_wait_p50)}</td>
                <td className={cx(TD_CLS, "text-right font-mono")}>
                  {m.active_tasks > 0 ? <Badge tone="info">{String(m.active_tasks)}</Badge> : <span className="text-faint-foreground">0</span>}
                </td>
              </tr>
            ))}
          </tbody>
        </table>
      </div>
    </Card>
  );
}

export function EvaluatorOverview({ catalog }: { catalog: GradingCatalog }) {
  const { locale, t } = useLocale();
  const ev = catalog.evaluation;
  if (!ev) return null;

  const sc = ev.system_score;
  const [zhGrade, enGrade, badgeTone, scoreCls] = GRADE_COPY[sc.grade];
  const diagnostics = deriveDiagnostics(catalog);
  const subScores = [
    [t("模型净通过率 (CleanPass)", "Model CleanPass"), sc.clean_pass_score === null ? "—" : `${sc.clean_pass_score}%`, t("首轮无超时通过率加权", "Weighted first-pass excl. timeouts")],
    [t("交互时延达标率 (SLA)", "Interactive SLA"), `${sc.interactive_sla_score}%`, "L1≤300s · L2≤420s · L3≤600s"],
    [t("实证样本覆盖率", "Evidence coverage"), `${sc.evidence_coverage_score}%`, t("活跃池中样本≥5的占比", "Active presets with ≥5 samples")],
    [t("场景池就绪率", "Scenario readiness"), `${sc.pool_readiness_score}%`, t("6 个场景中可路由的占比", "Routable cells out of 6")],
  ] as const;

  return (
    <div className="flex flex-col gap-5">
      <Card>
        <CardHeader
          icon={<Gauge size={14} />}
          title={
            <span className="inline-flex flex-wrap items-baseline gap-x-1.5">
              <span>{t("系统评估总分", "System Evaluation Score")}</span>
              <span className="font-normal text-muted-foreground">EffectFirstRouter</span>
            </span>
          }
          meta={
            <a href="#/scorecard" className={cx("inline-flex items-center gap-1 text-caption text-info hover:underline pointer-coarse:min-h-11", FOCUS_RING)}>
              <span>{t("查看系统交付评分卡", "Open System Scorecard")}</span>
              <ArrowUpRight size={12} />
            </a>
          }
        />
        <div className="space-y-3 p-4">
          <div className="flex flex-wrap items-center justify-between gap-3">
            <div className="space-y-0.5">
              <div className="flex items-center gap-2">
                <span className={cx("tnum font-mono text-title-lg font-bold", scoreCls)}>
                  {sc.overall_score}<span className="text-caption font-normal text-faint-foreground"> / 100</span>
                </span>
                <Badge tone={badgeTone}>{t(zhGrade, enGrade)}</Badge>
              </div>
              <p className="max-w-[65ch] text-caption text-muted-foreground">
                {t("三步决策：两轴分类 (SemanticAxisClassifier) → 净通过画像 (CleanPassEstimator) → 全局效果打分 (GlobalEffectScorer)。",
                   "3-stage pipeline: SemanticAxisClassifier → CleanPassEstimator → GlobalEffectScorer.")}
              </p>
              {(ev.classifier_status || ev.reprobe_interval_secs !== null) && (
                <div className="flex flex-wrap items-center gap-1.5 pt-1 text-micro">
                  {ev.classifier_status && (() => {
                    const cs = ev.classifier_status;
                    const tone = cs.effective_method === "llm-two-axis" ? "success" : cs.effective_method === "degraded_to_rules" ? "warning" : "neutral";
                    const tag = cs.effective_method === "llm-two-axis"
                      ? t(`llm-two-axis (${cs.configured_endpoints}端点${cs.cooling_endpoints > 0 ? `·${cs.cooling_endpoints}冷却` : ""})`, `llm-two-axis (${cs.configured_endpoints}ep${cs.cooling_endpoints > 0 ? `·${cs.cooling_endpoints}cool` : ""})`)
                      : cs.effective_method === "degraded_to_rules" ? t(`降级规则 (${cs.cooling_endpoints}/${cs.configured_endpoints}冷却)`, `degraded (${cs.cooling_endpoints}/${cs.configured_endpoints}cool)`) : "rule-two-axis";
                    return <Badge tone={tone} title={cs.primary_model ?? undefined}>{`${t("两轴分类器", "Classifier")} ${tag}${cs.primary_model ? ` · ${cs.primary_model}` : ""}`}</Badge>;
                  })()}
                  <Badge tone={ev.reprobe_interval_secs !== null ? "info" : "neutral"}>
                    {ev.reprobe_interval_secs !== null ? t(`异步探针 ${ev.reprobe_interval_secs}s`, `Canary ON ${ev.reprobe_interval_secs}s`) : t("异步探针 未开启", "Canary OFF")}
                  </Badge>
                </div>
              )}
            </div>
            <Badge tone={diagnostics.some((d) => d.severity === "high") ? "danger" : "info"}>
              {t(`${diagnostics.length} 条 RSI 升级信号`, `${diagnostics.length} RSI upgrade signal(s)`)}
            </Badge>
          </div>
          <div className="grid grid-cols-2 gap-2.5 lg:grid-cols-4">
            {subScores.map(([label, value, hint]) => (
              <div key={label} className="min-w-0 rounded-md border border-surface-border bg-inset/40 px-3 py-2">
                <div className="leading-snug text-micro text-muted-foreground" title={label}>{label}</div>
                <div className="tnum font-mono text-title font-semibold text-foreground">{value}</div>
                <div className="leading-snug text-micro text-faint-foreground" title={hint}>{hint}</div>
              </div>
            ))}
          </div>
          {ev.loss_attribution && (() => {
            const la = ev.loss_attribution;
            const winText = formatWindowSince(la.window_since_ms, locale);
            const items = [
              ["router_misclassification", t(`${la.router_misclassification} 任务`, `${la.router_misclassification} tasks`), la.router_misclassification_24h],
              ["model_capability_or_speed", t(`${la.model_capability_or_speed} 任务`, `${la.model_capability_or_speed} tasks`), la.model_capability_or_speed_24h],
              ["harness_compat", t(`${la.harness_compat} 任务`, `${la.harness_compat} tasks`), la.harness_compat_24h],
              ["system_friction", la.system_friction_tasks !== null ? t(`${la.system_friction_tasks} 任务 (${la.system_friction} 次)`, `${la.system_friction_tasks} tasks (${la.system_friction}×)`) : t(`${la.system_friction} 次`, `${la.system_friction}×`), la.system_friction_tasks_24h ?? la.system_friction_24h],
            ] as const;
            return (
              <div className="space-y-2 border-t border-surface-border pt-3">
                {winText && (
                  <div className="flex flex-wrap items-center gap-2 text-micro text-faint-foreground">
                    <span>{t(`归因窗口 ${winText}（按任务数对比主瓶颈）`, `Window ${winText} (top by task count)`)}</span>
                    {la.system_friction_24h !== null && <Badge tone={la.system_friction_24h === 0 ? "success" : "warning"}>{t(`基建摩擦近 24h: ${la.system_friction_24h} 次`, `Infra 24h: ${la.system_friction_24h}`)}</Badge>}
                  </div>
                )}
                <div className="grid grid-cols-1 gap-2 sm:grid-cols-2 lg:grid-cols-4">
                  {items.map(([key, display, n24]) => {
                    const isPrimary = la.primary_bottleneck === key;
                    const [zh, en] = BLAME_LABELS[key];
                    return (
                      <div key={key} className={cx("flex min-w-0 flex-wrap items-center justify-between gap-x-2 gap-y-1 rounded-md border px-2.5 py-1.5 text-micro", isPrimary ? "border-warning/60 bg-warning/5" : "border-surface-border bg-surface/50")}>
                        <span className="min-w-0 text-muted-foreground" title={t(zh, en)}>{t(zh, en)}</span>
                        <span className="flex min-w-0 flex-wrap items-center gap-1.5 font-mono font-semibold text-foreground">
                          <span className="tnum">{display}</span>
                          {n24 !== null && <span className="font-normal text-faint-foreground">{`24h:${n24}`}</span>}
                          {isPrimary && <Badge tone="warning">{t("主瓶颈", "Top")}</Badge>}
                        </span>
                      </div>
                    );
                  })}
                </div>
              </div>
            );
          })()}
          {ev.drift_alerts.length > 0 && (() => {
            const degraded = ev.drift_alerts.filter((d) => d.drift_status === "degraded");
            const stable = ev.drift_alerts.filter((d) => d.drift_status === "stable").length;
            const insufficient = ev.drift_alerts.filter((d) => d.drift_status === "insufficient_data").length;
            return (
              <div className="flex flex-wrap items-center gap-2 border-t border-surface-border pt-2.5 text-micro">
                <span className="inline-flex items-center gap-1 font-medium text-muted-foreground"><Activity size={12} />{t("7d/30d 漂移哨兵", "7d/30d Drift Guard")}</span>
                <Badge tone={degraded.length > 0 ? "danger" : stable > 0 ? "success" : "neutral"}>{t(`${degraded.length} 漂移 · ${stable} 稳定 · ${insufficient} 样本不足`, `${degraded.length} drifted · ${stable} stable · ${insufficient} insufficient`)}</Badge>
                {degraded.map((d) => (
                  <Badge key={d.preset_id} tone={d.quality_drift ? "danger" : "warning"}>{`${d.preset_id}: ${formatBpsPercent(d.baseline_clean_pass_bps)}→${formatBpsPercent(d.recent_clean_pass_bps)} (n=${d.baseline_samples}→${d.recent_samples}) · p80 ${d.baseline_p80_secs}s→${d.recent_p80_secs}s (${Math.floor(d.p80_ratio_bps / 100)}%)${d.mix_shifted ? " mix" : ""}`}</Badge>
                ))}
              </div>
            );
          })()}
        </div>
      </Card>

      {ev.pillars && <ThreePillarCard pillars={ev.pillars} />}

      {ev.proof_chain && <ProofChainCard proofChain={ev.proof_chain} />}

      {(ev.funnel || ev.attribution) && <FunnelAndAttributionCard funnel={ev.funnel} attribution={ev.attribution} />}

      {ev.missions_summary.length > 0 && <MissionsSummaryCard missions={ev.missions_summary} />}

      {ev.counterfactual && <CounterfactualCard counterfactual={ev.counterfactual} />}

      <Card>
        <CardHeader
          icon={<Trophy size={14} />}
          title={<span>{t("Model × Harness 实测排行榜", "Model × Harness Leaderboard")}</span>}
          meta={<span className="text-caption text-muted-foreground">{t("按净通过率 (CleanPass) 与 p80 耗时横向对比，识别最佳组合", "Ranked by CleanPass and p80 latency across model + harness pairs")}</span>}
        />
        <div className="overflow-x-auto">
          <table className="tnum w-full min-w-[740px] border-collapse text-left text-caption">
            <thead>
              <tr className="border-b border-surface-border bg-inset/30">
                <th className={TH_CLS}>{t("组合 (Model × Harness)", "Model × Harness")}</th>
                <th className={TH_CLS}>{t("分层", "Tier")}</th>
                <th className={cx(TH_CLS, "text-right")}>{t("净通过率", "CleanPass")}</th>
                <th className={cx(TH_CLS, "text-right")}>{t("p50 / p80 耗时", "p50 / p80 exec")}</th>
                <th className={cx(TH_CLS, "text-right")}>{t("超时 / 返工", "Timeout / Rework")}</th>
                <th className={cx(TH_CLS, "text-right")}>{t("样本", "Samples")}</th>
                <th className={TH_CLS}>{t("推荐定位", "Recommended fit")}</th>
              </tr>
            </thead>
            <tbody className="divide-y divide-surface-border">
              {ev.model_harness_leaderboard.map((row) => {
                const [fitZh, fitEn, fitTone] = FIT_LABELS[row.recommended_fit];
                const tiers = Object.entries(row.by_difficulty);
                return (
                  <tr key={row.preset_id} className="hover:bg-surface-hover/40">
                    <td className={TD_CLS}>
                      <div className="flex flex-wrap items-center gap-1.5">
                        <span className="font-mono font-semibold text-foreground">{row.preset_id}</span>
                        <Badge tone="neutral">{row.harness}</Badge>
                        {row.canary_due && <Badge tone="success">{t("Canary 就绪", "Canary due")}</Badge>}
                      </div>
                      <div className="max-w-[24rem] truncate font-mono text-micro text-muted-foreground" title={row.model}>{row.model}</div>
                      {(tiers.length > 0 || row.infra_fault_samples > 0) && (
                        <div className="mt-1 flex flex-wrap items-center gap-1.5 text-micro text-faint-foreground">
                          {tiers.map(([tier, ts]) => <span key={tier} className="rounded bg-inset px-1.5 py-0.5 font-mono">{`${tier.toUpperCase()}:${ts.judged_samples}`}</span>)}
                          {row.infra_fault_samples > 0 && <span className="text-muted-foreground">{t(`基建剔除 ${row.infra_fault_samples}`, `infra excl. ${row.infra_fault_samples}`)}</span>}
                        </div>
                      )}
                    </td>
                    <td className={TD_CLS}>
                      {row.routing_grade ? <Badge tone={gradeTone(row.routing_grade)}>{row.routing_grade.toUpperCase()}</Badge> : <span className="text-faint-foreground">—</span>}
                    </td>
                    <td className={cx(TD_CLS, "text-right font-mono font-semibold")}>{formatBpsPercent(row.clean_pass_bps)}</td>
                    <td className={cx(TD_CLS, "text-right font-mono")}>
                      <div>{row.p80_exec_secs !== null ? `${row.median_exec_secs ?? "—"}s / ${row.p80_exec_secs}s` : "—"}</div>
                      {row.median_verify_secs !== null && (
                        <div className="text-micro text-faint-foreground">{t(`门禁 ${row.median_verify_secs}s`, `gate ${row.median_verify_secs}s`)}</div>
                      )}
                    </td>
                    <td className={cx(TD_CLS, "text-right font-mono")}>
                      <span className={row.timeout_samples > 0 ? "font-semibold text-destructive" : "text-muted-foreground"}>{row.timeout_samples}</span>
                      {" / "}
                      <span className={row.rework_samples > 0 ? "text-warning" : "text-muted-foreground"}>{row.rework_samples}</span>
                    </td>
                    <td className={cx(TD_CLS, "text-right font-mono text-muted-foreground")}>{row.judged_samples}</td>
                    <td className={TD_CLS}><Badge tone={fitTone}>{t(fitZh, fitEn)}</Badge></td>
                  </tr>
                );
              })}
            </tbody>
          </table>
        </div>
      </Card>

      {ev.model_harness_matrix.some((m) => m.harness_count >= 2) && (
        <Card>
          <CardHeader
            icon={<GitCompare size={14} />}
            title={<span>{t("同模型 × 多 Harness 横向对比", "Model × Harness 2D Matrix")}</span>}
            meta={<span className="text-caption text-muted-foreground">{t("同一模型在不同 Harness 下的实测净通过率与 p80 差距", "Compare the same model across harnesses side-by-side")}</span>}
          />
          <div className="grid grid-cols-1 gap-3 p-4 lg:grid-cols-2">
            {ev.model_harness_matrix.filter((m) => m.harness_count >= 2).map((m) => (
              <div key={m.model} className="min-w-0 space-y-2 rounded-md border border-surface-border bg-inset/30 p-3">
                <div className="flex flex-wrap items-center justify-between gap-2">
                  <span className="min-w-0 truncate font-mono text-label font-semibold text-foreground" title={m.model}>{m.model}</span>
                  <Badge tone="success">{t(`最佳：${m.best_harness}`, `Best: ${m.best_harness}`)}</Badge>
                </div>
                {m.comparison_note && <p className="max-w-[65ch] text-micro text-muted-foreground">{m.comparison_note}</p>}
                <div className="grid grid-cols-1 gap-1.5 sm:grid-cols-2">
                  {m.harnesses.map((h) => (
                    <div
                      key={h.preset_id}
                      className={cx(
                        "min-w-0 rounded border px-2.5 py-1.5 text-micro",
                        h.preset_id === m.best_preset_id ? "border-success/50 bg-success/5" : "border-surface-border bg-surface/60",
                      )}
                    >
                      <div className="flex items-center justify-between gap-1 font-mono font-semibold text-foreground">
                        <span>{h.harness}</span>
                        <span>{formatBpsPercent(h.clean_pass_bps)}</span>
                      </div>
                      <div className="tnum flex justify-between gap-2 text-faint-foreground">
                        <span className="min-w-0 truncate" title={h.preset_id}>{h.preset_id}</span>
                        <span className="shrink-0">{h.p80_exec_secs !== null ? `${h.p80_exec_secs}s` : "—"}</span>
                      </div>
                    </div>
                  ))}
                </div>
              </div>
            ))}
          </div>
        </Card>
      )}

      <Card>
        <CardHeader
          icon={<Compass size={14} />}
          title={<span>{t("场景路由速查矩阵 (难度 × 急迫度)", "Scenario Routing Matrix (Difficulty × Urgency)")}</span>}
          meta={<span className="text-caption text-muted-foreground">{t("一眼看清 6 类场景下 EffectFirstRouter 当前自动选用哪个模型", "Live EffectFirstRouter (Auto) selection across all 6 scenarios")}</span>}
        />
        <div className="grid grid-cols-1 gap-2.5 p-4 md:grid-cols-2 lg:grid-cols-3">
          {ev.scenario_matrix.map((cell) => (
            <div
              key={`${cell.difficulty}-${cell.urgency}`}
              className={cx("flex min-w-0 flex-col gap-1.5 rounded-md border p-3", cell.within_sla ? "border-surface-border bg-inset/40" : "border-warning/50 bg-warning/5")}
            >
              <div className="flex items-center justify-between gap-2">
                <div className="flex items-center gap-1.5">
                  <Badge tone={gradeTone(cell.difficulty)}>{cell.difficulty.toUpperCase()}</Badge>
                  <span className="text-label font-semibold text-foreground">
                    {cell.urgency === "interactive" ? t("交互实时", "Interactive") : t("后台异步", "Async / Batch")}
                  </span>
                  {cell.selected_grade && cell.selected_grade !== cell.difficulty && (
                    <Badge tone="warning">{t(`${cell.selected_grade.toUpperCase()} 兜底`, `${cell.selected_grade.toUpperCase()} fallback`)}</Badge>
                  )}
                </div>
                <Badge tone={cell.evidence_mode === "empirical" ? "success" : cell.evidence_mode === "cold_start" ? "info" : "danger"}>
                  {cell.evidence_mode === "empirical" ? t("实证排序", "Empirical") : cell.evidence_mode === "cold_start" ? t("冷启动先验", "Cold-start") : t("无可用", "None")}
                </Badge>
              </div>
              {cell.selected_preset_id ? (
                <>
                  <div className="truncate font-mono text-body font-semibold text-foreground" title={cell.selected_preset_id}>{cell.selected_preset_id}</div>
                  <div className="truncate font-mono text-micro text-muted-foreground" title={`${cell.harness}/${cell.model}`}>{cell.harness}/{cell.model}</div>
                  <div className="tnum flex flex-wrap gap-x-2 text-micro text-muted-foreground">
                    <span>{t("净通过", "CleanPass")} {formatBpsPercent(cell.clean_pass_bps)}</span>
                    <span>·</span>
                    <span>{cell.expected_secs ?? "—"}s{cell.sla_secs !== null ? ` (SLA ≤${cell.sla_secs}s)` : ""}</span>
                  </div>
                  {cell.exec_secs !== null && cell.queue_verify_secs !== null && (
                    <div className="tnum text-micro text-faint-foreground">{t(`总预期 ${cell.expected_secs ?? "—"}s（执行 ${cell.exec_secs}s · 队列/门禁 ${cell.queue_verify_secs}s）`, `est ${cell.expected_secs ?? "—"}s (exec ${cell.exec_secs}s · q/gate ${cell.queue_verify_secs}s)`)}</div>
                  )}
                </>
              ) : (
                <p className="max-w-[65ch] text-caption text-destructive">{cell.why || t("无可用候选", "No eligible candidate")}</p>
              )}
            </div>
          ))}
        </div>
      </Card>

      <Card>
        <CardHeader
          icon={<Sparkles size={14} className="text-warning" />}
          title={<span>{t("RSI 自进化诊断清单", "RSI Upgrade Signals")}</span>}
          meta={<span className="text-caption text-muted-foreground">{t("把评估发现的短板直接转化为可执行的系统升级动作", "Actionable findings ready for RSI upgrade cycles")}</span>}
        />
        <div className="p-4">
          {diagnostics.length === 0 ? (
            <p className="max-w-[65ch] text-caption text-success">{t("当前模型池、交互 SLA 与系统摩擦均健康，暂无高优 RSI 修复项。", "Pool, interactive SLA, and friction are healthy.")}</p>
          ) : (
            <ul className="divide-y divide-surface-border rounded-md border border-surface-border">
              {diagnostics.map((d) => (
                <li key={d.id} className="flex flex-col gap-2.5 px-3 py-2.5 sm:flex-row sm:items-start sm:justify-between sm:gap-3">
                  <div className="min-w-0 flex-1 space-y-1">
                    <div className="flex flex-wrap items-center gap-1.5">
                      <Badge tone={d.severity === "high" ? "danger" : d.severity === "medium" ? "warning" : "info"}>
                        {trKey(locale, { high: ["高优", "High"], medium: ["中优", "Medium"], info: ["提示", "Info"] }, d.severity)}
                      </Badge>
                      {d.blame_bucket && BLAME_LABELS[d.blame_bucket] && (
                        <Badge tone="neutral">{t(BLAME_LABELS[d.blame_bucket][0], BLAME_LABELS[d.blame_bucket][1])}</Badge>
                      )}
                      {d.expected_score_gain !== null && d.expected_score_gain > 0 && (
                        <Badge tone="info">{`+${d.expected_score_gain} ${t("分", "pts")}`}</Badge>
                      )}
                      <span className="min-w-0 break-words font-mono text-label font-semibold text-foreground">{d.target}</span>
                      <span className="text-micro text-faint-foreground">{d.category}</span>
                    </div>
                    <p className="max-w-[65ch] text-caption text-foreground/90">{d.finding}</p>
                    {d.recommended_action && (
                      <p className="min-w-0 max-w-[65ch] break-words text-micro text-muted-foreground">
                        {`${t("建议动作：", "Action: ")}${d.recommended_action}`}
                      </p>
                    )}
                    <code data-allow-x-scroll="true" className="block max-w-full overflow-x-auto whitespace-nowrap rounded bg-inset/60 px-1.5 py-0.5 font-mono text-micro text-foreground/85 select-all">
                      {d.rsi_command}
                    </code>
                  </div>
                  <button
                    type="button"
                    onClick={() => openMasterWithContext({ kind: "alert", id: d.id, severity: `${d.severity} · ${d.finding} -> ${d.rsi_command}` })}
                    className={cx("inline-flex shrink-0 self-start items-center gap-1 rounded-md border border-surface-border bg-surface px-2.5 py-1.5 text-micro font-medium text-foreground hover:bg-surface-hover pointer-coarse:min-h-11", FOCUS_RING)}
                  >
                    <MessageSquareText size={12} />
                    <span>{t("交给主控 RSI 升级", "Send to Master RSI")}</span>
                  </button>
                </li>
              ))}
            </ul>
          )}
        </div>
      </Card>
    </div>
  );
}
