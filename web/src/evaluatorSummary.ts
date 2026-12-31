// Pure five-dimension status and contextual brief for the #/grading evaluator.
import { formatPct } from "./format.ts";
import { formatBpsPercent, type EvaluationReport, type GradingCatalog, type RsiDiagnosticItem } from "./grading.ts";
import type { BadgeTone } from "./taskGrading.ts";

type DimensionStatus = "healthy" | "watch" | "risk" | "unknown";
type EvaluatorDimensionId = "clean_pass" | "sla" | "evidence" | "stability" | "resource";

export interface EvaluatorDimension {
  id: EvaluatorDimensionId; score: number | null; status: DimensionStatus; tone: BadgeTone;
  labelZh: string; labelEn: string; detailZh: string; detailEn: string;
}

export interface EvaluatorBrief {
  tone: BadgeTone; gradeZh: string; gradeEn: string; bodyZh: string; bodyEn: string; signalCount: number; highCount: number;
}

export const EVALUATOR_GRADE_META: Record<EvaluationReport["system_score"]["grade"], { zh: string; en: string; tone: BadgeTone }> = {
  healthy: { zh: "系统健康", en: "Healthy", tone: "success" },
  degraded: { zh: "存在短板 · 建议 RSI 升级", en: "Degraded · RSI advised", tone: "warning" },
  cold_start: { zh: "冷启动积累中", en: "Cold-start", tone: "info" },
};

export const DIMENSION_STATUS_LABELS: Record<DimensionStatus, [string, string]> = {
  healthy: ["健康", "Healthy"],
  watch: ["关注", "Watch"],
  risk: ["短板", "At risk"],
  unknown: ["待积累", "Pending"],
};

export const BLAME_LABELS: Record<string, [string, string]> = {
  router_misclassification: ["路由误判", "Router misclass"],
  model_capability_or_speed: ["模型能力/慢速", "Model / speed"],
  harness_compat: ["Harness 兼容", "Harness compat"],
  system_friction: ["基建摩擦", "System friction"],
  none: ["无明显短板", "None"],
};

const PILLAR_BRIEF_LABELS: Record<string, [string, string]> = {
  performance: ["性能（延迟瀑布）", "performance (latency)"],
  stability: ["稳定性（摩擦与首过）", "stability (friction & first-pass)"],
  resource: ["资源利用率与配额", "resource efficiency & quotas"],
};

const scoreTone = (score: number | null, warningSignal = false): { status: DimensionStatus; tone: BadgeTone } => {
  if (score === null) return { status: "unknown", tone: "neutral" };
  if (score >= 80) return warningSignal ? { status: "watch", tone: "warning" } : { status: "healthy", tone: "success" };
  if (score >= 60) return { status: "watch", tone: "warning" };
  return { status: "risk", tone: "danger" };
};

export function deriveRsiDiagnostics(catalog: GradingCatalog): RsiDiagnosticItem[] {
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

export function evaluatorDimensions(catalog: GradingCatalog): EvaluatorDimension[] {
  const ev = catalog.evaluation;
  if (!ev) return [];
  const sc = ev.system_score;
  const pillars = ev.pillars;
  const slaBreaches = ev.scenario_matrix.filter((c) => c.urgency === "interactive" && c.selected_preset_id !== null && !c.within_sla).length;

  const cleanTone = scoreTone(sc.clean_pass_score);
  const slaTone = scoreTone(sc.interactive_sla_score, slaBreaches > 0);
  const evTone = scoreTone(sc.evidence_coverage_score);
  const stabScore = pillars ? pillars.stability.score : null;
  const resScore = pillars ? pillars.resource.score : null;
  const stabTone = scoreTone(stabScore);
  const resTone = scoreTone(resScore);

  return [
    {
      id: "clean_pass", score: sc.clean_pass_score, ...cleanTone, labelZh: "模型净通过", labelEn: "Model CleanPass",
      detailZh: sc.clean_pass_score === null ? "样本不足，暂不计入净通过" : "活跃池首轮无超时通过率",
      detailEn: sc.clean_pass_score === null ? "Insufficient judged samples" : "Weighted first-pass excl. timeouts",
    },
    {
      id: "sla", score: sc.interactive_sla_score, ...slaTone, labelZh: "交互时延 SLA", labelEn: "Interactive SLA",
      detailZh: slaBreaches > 0 ? `${slaBreaches} 个交互场景超出 SLA` : "L1≤300s · L2≤420s · L3≤600s",
      detailEn: slaBreaches > 0 ? `${slaBreaches} interactive cell(s) over SLA` : "L1≤300s · L2≤420s · L3≤600s",
    },
    {
      id: "evidence", score: sc.evidence_coverage_score, ...evTone, labelZh: "实证覆盖率", labelEn: "Evidence coverage",
      detailZh: `场景池就绪 ${sc.pool_readiness_score}%`, detailEn: `Pool readiness ${sc.pool_readiness_score}%`,
    },
    {
      id: "stability", score: stabScore, ...stabTone, labelZh: "运行稳定性", labelEn: "Stability",
      detailZh: pillars ? `健康节点 ${pillars.stability.healthy_nodes}/${pillars.stability.total_nodes} · 摩擦税 ${formatBpsPercent(pillars.stability.infra_friction_tax_bps)}` : "三柱稳定性数据未上报",
      detailEn: pillars ? `Nodes ${pillars.stability.healthy_nodes}/${pillars.stability.total_nodes} · friction tax ${formatBpsPercent(pillars.stability.infra_friction_tax_bps)}` : "Three-pillar stability not reported",
    },
    {
      id: "resource", score: resScore, ...resTone, labelZh: "资源效率", labelEn: "Resource efficiency",
      detailZh: pillars ? `有效产出 ${formatPct(pillars.resource.goodput_pct)} · 配额余量 ${formatPct(pillars.resource.quota_headroom_pct)}` : "三柱资源数据未上报",
      detailEn: pillars ? `Goodput ${formatPct(pillars.resource.goodput_pct)} · quota headroom ${formatPct(pillars.resource.quota_headroom_pct)}` : "Three-pillar resource not reported",
    },
  ];
}

const clipText = (s: string, max = 72): string => (s.length > max ? `${s.slice(0, max - 1)}…` : s);

export function buildEvaluatorBrief(catalog: GradingCatalog): EvaluatorBrief {
  const ev = catalog.evaluation;
  const grade = ev ? EVALUATOR_GRADE_META[ev.system_score.grade] : EVALUATOR_GRADE_META.cold_start;
  if (!ev) {
    return {
      tone: "info",
      gradeZh: grade.zh,
      gradeEn: grade.en,
      bodyZh: "评估快照尚未上报，展示分级目录与任务回放。",
      bodyEn: "Evaluation snapshot not reported yet; showing preset catalog and task replay.",
      signalCount: 0,
      highCount: 0,
    };
  }

  const sc = ev.system_score;
  const diagnostics = deriveRsiDiagnostics(catalog);
  const high = diagnostics.filter((d) => d.severity === "high");
  const weakest = ev.pillars ? PILLAR_BRIEF_LABELS[ev.pillars.weakest_pillar] : null;
  const blameKey = ev.loss_attribution?.primary_bottleneck ?? "none";
  const blame = Object.hasOwn(BLAME_LABELS, blameKey) ? BLAME_LABELS[blameKey] : null;
  const drifted = ev.drift_alerts.filter((d) => d.drift_status === "degraded").length;
  const top = diagnostics[0] ?? null;

  const zh: string[] = [];
  const en: string[] = [];
  if (sc.clean_pass_score === null || sc.grade === "cold_start") {
    zh.push(`实证样本仍在积累（覆盖率 ${sc.evidence_coverage_score}%），场景池就绪 ${sc.pool_readiness_score}%`);
    en.push(`Empirical samples still accumulating (${sc.evidence_coverage_score}% coverage, ${sc.pool_readiness_score}% pool readiness)`);
  }
  if (weakest) {
    zh.push(`当前最弱柱为${weakest[0]}`);
    en.push(`Weakest pillar is ${weakest[1]}`);
  } else if (blame && blameKey !== "none") {
    zh.push(`主要损失来源为${blame[0]}`);
    en.push(`Primary loss source is ${blame[1]}`);
  }
  if (drifted > 0) {
    zh.push(`${drifted} 个预设触发 7d/30d 漂移告警`);
    en.push(`${drifted} preset(s) flagged by the 7d/30d drift guard`);
  }
  if (top) {
    const action = clipText(top.recommended_action || top.finding);
    zh.push(`优先处理 ${top.target}：${action}（共 ${diagnostics.length} 条 RSI 信号）`);
    en.push(`Focus on ${top.target} first: ${action} (${diagnostics.length} RSI signal(s) total)`);
  } else {
    zh.push("模型池、交互 SLA 与基建摩擦暂无明显短板");
    en.push("Model pool, interactive SLA and infrastructure friction are healthy");
  }

  const tone: BadgeTone =
    high.length > 0
      ? "danger"
      : sc.grade === "healthy" && diagnostics.length === 0
        ? "success"
        : sc.grade === "cold_start"
          ? "info"
          : "warning";
  return {
    tone,
    gradeZh: grade.zh,
    gradeEn: grade.en,
    bodyZh: `${zh.join("；")}。`,
    bodyEn: `${en.join("; ")}.`,
    signalCount: diagnostics.length,
    highCount: high.length,
  };
}
