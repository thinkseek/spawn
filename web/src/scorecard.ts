// Read model and formatting helpers for `/api/scorecard`.
import { normalizeAbExperiments, normalizeAbGains } from "./abExperiments.ts";
import { readApi } from "./api.ts";
import { formatUsd } from "./cost.ts";
import { compactCount } from "./format.ts";
import { tr, type Locale } from "./i18n.ts";
import { formatCost, formatDecimal, modelCostText, modelCostTitle } from "./scorecardFormat.ts";
import { normalizeSystemFriction } from "./systemFriction.ts";
import { tokenReachOf } from "./tokenReach.ts";
import {
  readObject as object,
  readList as list,
  readText as text,
  readNumber as number,
  readOptionalNumber as optionalNumber,
  readNumRecord,
  type JsonObject,
} from "./wire.ts";

export { formatDecimal };

export const DIMENSION_KEYS = [
  "throughput",
  "lead_time",
  "report_to_live",
  "first_pass",
  "rework",
  "autonomy",
  "reliability",
  "cost",
  "gate_time",
] as const;
export type DimensionKey = (typeof DIMENSION_KEYS)[number];
export type Better = "higher" | "lower";
export type Trend = "better" | "worse" | "same";
export type TrendTone = "good" | "bad" | "flat";
export const WINDOW_PRESETS = ["24h", "7d", "30d", "90d"] as const;
export type WindowPreset = (typeof WINDOW_PRESETS)[number];

export interface ScorecardQuery {
  mission?: number | string | null;
  since?: string | null;
  until?: string | null;
}
export interface Words {
  zh: string;
  en: string;
}
export interface DimensionInfo {
  label: Words;
  unit: Words;
}
export interface Shown {
  text: string;
  title: string;
  enough: boolean;
}
export interface TrendMark {
  arrow: "↑" | "↓" | "→";
  tone: TrendTone;
  label: string;
}
export interface Part {
  label: string;
  value: string;
  title?: string;
}
export interface PartGroup {
  title: string | null;
  parts: Part[];
}

const DEFAULT_BETTER: Record<DimensionKey, Better> = {
  throughput: "higher",
  lead_time: "lower",
  report_to_live: "lower",
  first_pass: "higher",
  rework: "lower",
  autonomy: "lower",
  reliability: "lower",
  cost: "lower",
  gate_time: "lower",
};

function normalizeBase(raw: JsonObject, key: DimensionKey) {
  const enough = raw.enough === true;
  const trend: Trend | null =
    raw.trend === "better" || raw.trend === "worse" || raw.trend === "same" ? raw.trend : null;
  const better: Better =
    raw.better === "higher" || raw.better === "lower" ? raw.better : DEFAULT_BETTER[key];
  return {
    value: enough ? optionalNumber(raw.value) : null,
    n: number(raw.n),
    enough,
    better,
    previous: optionalNumber(raw.previous),
    trend,
  };
}

export interface ModelCost {
  tokens: number;
  per_landed: number | null;
}

export function normalizeDimensions(value: unknown) {
  const raw = object(value);
  const part = (k: DimensionKey) => object(raw[k]);
  const base = (k: DimensionKey) => normalizeBase(part(k), k);
  const perLanding = (k: DimensionKey, field: unknown) =>
    part(k).enough === true ? optionalNumber(field) : null;

  const tp = part("throughput");
  const lt = part("lead_time");
  const rtl = part("report_to_live");
  const fp = part("first_pass");
  const rw = part("rework");
  const au = part("autonomy");
  const rel = part("reliability");
  const cost = part("cost");
  const gt = part("gate_time");

  const byModel: Record<string, ModelCost> = {};
  for (const [model, entry] of Object.entries(object(cost.by_model))) {
    const mc = object(entry);
    byModel[model] = { tokens: number(mc.tokens), per_landed: perLanding("cost", mc.per_landed) };
  }

  return {
    throughput: { ...base("throughput"), landed: number(tp.landed), open_hours: number(tp.open_hours) },
    lead_time: { ...base("lead_time"), p90: perLanding("lead_time", lt.p90) },
    report_to_live: {
      ...base("report_to_live"),
      p90: perLanding("report_to_live", rtl.p90),
      not_live: number(rtl.not_live),
    },
    first_pass: { ...base("first_pass"), first_pass: number(fp.first_pass) },
    rework: {
      ...base("rework"),
      send_backs: number(rw.send_backs),
      by_verdict: readNumRecord(rw.by_verdict),
    },
    autonomy: {
      ...base("autonomy"),
      interventions: number(au.interventions),
      by_kind: readNumRecord(au.by_kind),
    },
    reliability: {
      ...base("reliability"),
      events: number(rel.events),
      by_kind: readNumRecord(rel.by_kind),
    },
    cost: {
      ...base("cost"),
      tokens: number(cost.tokens),
      by_model: byModel,
      gate_ms: number(cost.gate_ms),
      gate_ms_per_landed: perLanding("cost", cost.gate_ms_per_landed),
      usd_total: optionalNumber(cost.usd_total),
      usd_per_landing: optionalNumber(cost.usd_per_landing),
      previous_usd_per_landing: optionalNumber(cost.previous_usd_per_landing),
      pg_tokens: number(cost.pg_tokens),
      unpriced_tokens: number(cost.unpriced_tokens),
    },
    gate_time: {
      ...base("gate_time"),
      runs: number(gt.runs),
      task_runs: gt.task_runs === undefined ? number(gt.runs) : number(gt.task_runs),
      owner_runs: number(gt.owner_runs),
      total_ms: number(gt.total_ms),
      undecided_ms: number(gt.undecided_ms),
      undecided_runs: number(gt.undecided_runs),
    },
  };
}

export function normalizeTrust(value: unknown) {
  const raw = object(value);
  const enough = raw.enough === true;
  const trend: Trend | null =
    raw.trend === "better" || raw.trend === "worse" || raw.trend === "same" ? raw.trend : null;
  const p = object(raw.pillars);
  const [comp, cfp, ho, ver] = [object(p.completion), object(p.clean_first_pass), object(p.hands_off), object(p.verification)];
  return {
    value: enough ? optionalNumber(raw.value) : null,
    n: number(raw.n),
    enough,
    better: "higher" as Better,
    previous: optionalNumber(raw.previous),
    trend,
    pillars: {
      completion: { weight: number(comp.weight), value: optionalNumber(comp.value), passed: number(comp.passed), total: number(comp.total) },
      clean_first_pass: { weight: number(cfp.weight), value: optionalNumber(cfp.value), passed: number(cfp.passed), total: number(cfp.total) },
      hands_off: { weight: number(ho.weight), value: optionalNumber(ho.value), interventions: number(ho.interventions), landed: number(ho.landed) },
      verification: { weight: number(ver.weight), value: optionalNumber(ver.value), passed: number(ver.passed), total: number(ver.total), rolling_7d: ver.rolling_7d === true },
    },
  };
}
export type TrustScore = ReturnType<typeof normalizeTrust>;

export function normalizeScorecard(value: unknown) {
  const raw = object(value);
  return {
    since_ms: optionalNumber(raw.since_ms),
    until_ms: optionalNumber(raw.until_ms),
    previous_since_ms: optionalNumber(raw.previous_since_ms),
    min_n: number(raw.min_n),
    settling: raw.settling === true,
    ...tokenReachOf(raw),
    owner_runs_from_ms:
      "owner_runs_from_ms" in raw ? optionalNumber(raw.owner_runs_from_ms) : undefined,
    scopes: list(raw.scopes).map((entry) => {
      const s = object(entry);
      const scope: "fleet" | "mission" = s.scope === "mission" ? "mission" : "fleet";
      return {
        scope,
        mission: optionalNumber(s.mission),
        trust: normalizeTrust(s.trust),
        dimensions: normalizeDimensions(s.dimensions),
        systemFriction: normalizeSystemFriction(s.system_friction),
        abGains: normalizeAbGains(s.ab_gains),
        abExperiments: normalizeAbExperiments(s.ab_experiments),
        days: list(s.days).map((d) => {
          const rd = object(d);
          return {
            day: text(rd.day),
            trust: normalizeTrust(rd.trust),
            dimensions: normalizeDimensions(rd.dimensions),
          };
        }),
      };
    }),
  };
}

export type DimensionBase = ReturnType<typeof normalizeBase>;
export type Dimensions = ReturnType<typeof normalizeDimensions>;
export type GateTime = Dimensions["gate_time"];
export type Scorecard = ReturnType<typeof normalizeScorecard>;
export type ScorecardScope = Scorecard["scopes"][number];
export type ScorecardDay = ScorecardScope["days"][number];

export function scorecardQuery(query: ScorecardQuery): string {
  const parts: string[] = [];
  for (const key of ["mission", "since", "until"] as const) {
    const val = query[key];
    if (val === null || val === undefined) continue;
    const shown = String(val).trim();
    if (shown) parts.push(`${key}=${encodeURIComponent(shown)}`);
  }
  return parts.length === 0 ? "" : `?${parts.join("&")}`;
}

export const fetchScorecard = (query: ScorecardQuery, signal: AbortSignal): Promise<Scorecard> =>
  readApi(`/api/scorecard${scorecardQuery(query)}`, signal, normalizeScorecard);

const dim = (lzh: string, len: string, uzh: string, uen: string): DimensionInfo => ({
  label: { zh: lzh, en: len },
  unit: { zh: uzh, en: uen },
});

export const DIMENSION_INFO: Record<DimensionKey, DimensionInfo> = {
  throughput: dim("交付吞吐", "Throughput", "每开放小时落地数（↑ 越高越好）", "landings per open hour (↑ higher is better)"),
  lead_time: dim("端到端周期", "Lead time", "从派发到落地耗时（↓ 越低越好）", "dispatch to landing time (↓ lower is better)"),
  report_to_live: dim("报告到上线", "Report to live", "提交报告到线上生效耗时（↓ 越低越好）", "report to live deploy time (↓ lower is better)"),
  first_pass: dim("首轮一次通过率", "First-pass rate", "无需返工一次通过的占比（↑ 越高越好）", "share landed on first attempt (↑ higher is better)"),
  rework: dim("返工退回率", "Rework rate", "每次落地平均退回修改次数（↓ 越低越好）", "send-backs per landing (↓ lower is better)"),
  autonomy: dim("人工介入率", "Human intervention", "每次落地需人工介入次数（↓ 越低越自治）", "human interventions per landing (↓ lower = more autonomous)"),
  reliability: dim("系统故障率", "Fault rate", "每次落地触发基础设施故障次数（↓ 越低越好）", "infra fault events per landing (↓ lower is better)"),
  cost: dim("单次落地成本", "Cost per landing", "平均每次交付消耗的费用/Token（↓ 越低越好）", "spend per landing (↓ lower is better)"),
  gate_time: dim("门禁验证耗时", "Gate time", "单次自动化门禁校验耗时（↓ 越低越好）", "per automated gate run (↓ lower is better)"),
};

export const say = (locale: Locale, words: Words): string => tr(locale, words.zh, words.en);
export const nUnit = (key: DimensionKey, n: number, locale: Locale = "en"): string =>
  key === "gate_time"
    ? tr(locale, "次门禁", n === 1 ? "gate run" : "gate runs")
    : tr(locale, "次落地", n === 1 ? "landing" : "landings");
export const notEnoughText = (n: number, minN: number, locale: Locale = "en"): string =>
  tr(locale, `数据不足（n ${n}，至少 ${minN}）`, `not enough data (n ${n}, minimum ${minN})`);

export const formatHours = (ms: number | null): string =>
  ms === null || !Number.isFinite(ms) ? "—" : `${(ms / 3_600_000).toFixed(2)} h`;

export function formatSpan(ms: number | null): string {
  if (ms === null || !Number.isFinite(ms)) return "—";
  const sign = ms < 0 ? "-" : "";
  const abs = Math.abs(ms);
  if (abs < 1_000) return `${sign}${Math.round(abs)}ms`;
  const seconds = Math.round(abs / 1_000);
  if (seconds < 60) return `${sign}${seconds}s`;
  if (seconds < 600) {
    const rest = seconds % 60;
    return `${sign}${Math.floor(seconds / 60)}m${rest ? ` ${rest}s` : ""}`;
  }
  const minutes = Math.round(seconds / 60);
  if (minutes < 60) return `${sign}${minutes}m`;
  const rest = minutes % 60;
  return `${sign}${Math.floor(minutes / 60)}h${rest ? ` ${rest}m` : ""}`;
}

export const msTitle = (ms: number | null): string =>
  ms === null || !Number.isFinite(ms) ? "" : `${formatDecimal(ms, 0)} ms (${formatHours(ms)})`;

export function formatValue(key: DimensionKey, value: number | null): string {
  if (value === null || !Number.isFinite(value)) return "—";
  if (key === "lead_time" || key === "report_to_live" || key === "gate_time")
    return formatSpan(value);
  if (key === "first_pass") return `${formatDecimal(value * 100, 1)}%`;
  if (key === "throughput") return `${formatDecimal(value, 3)}/h`;
  if (key === "cost") return formatCost(value);
  return formatDecimal(value, 3);
}

export function rawTitle(key: DimensionKey, value: number | null): string {
  if (value === null || !Number.isFinite(value)) return "";
  if (key === "lead_time" || key === "report_to_live" || key === "gate_time") return msTitle(value);
  return key === "first_pass" ? `share ${value}` : String(value);
}

export function showValue(
  key: DimensionKey,
  dimension: DimensionBase,
  minN: number,
  locale: Locale = "en",
): Shown {
  if (!dimension.enough) {
    const words = notEnoughText(dimension.n, minN, locale);
    return { text: words, title: words, enough: false };
  }
  return {
    text: formatValue(key, dimension.value),
    title: rawTitle(key, dimension.value),
    enough: true,
  };
}

export function showCell(
  key: DimensionKey,
  dimension: DimensionBase,
  minN: number,
  locale: Locale = "en",
): Shown {
  if (!dimension.enough)
    return { text: "—", title: notEnoughText(dimension.n, minN, locale), enough: false };
  const raw = rawTitle(key, dimension.value);
  const n = `n ${dimension.n} ${nUnit(key, dimension.n, locale)}`;
  return {
    text: formatValue(key, dimension.value),
    title: raw ? `${raw} · ${n}` : n,
    enough: true,
  };
}

export function trendMark(
  trend: Trend | null,
  better: Better,
  locale: Locale = "en",
): TrendMark | null {
  if (trend === null) return null;
  if (trend === "same") return { arrow: "→", tone: "flat", label: tr(locale, "持平", "same") };
  const up = (trend === "better") === (better === "higher");
  return {
    arrow: up ? "↑" : "↓",
    tone: trend === "better" ? "good" : "bad",
    label: trend === "better" ? tr(locale, "变好", "better") : tr(locale, "变差", "worse"),
  };
}

const PART_ZH: Record<string, string> = {
  accepted: "通过",
  rejected: "拒绝",
  aborted: "中止",
  conflict: "冲突",
  incompatible: "基线冲突",
  stale: "过期",
  no_room: "无槽位",
  host_fault: "主机故障",
  command: "命令",
  pause: "暂停",
  resume: "恢复",
  owner_task: "指派任务",
  cancel_reassign: "取消改派",
};

export const partLabel = (key: string, locale: Locale = "en"): string =>
  locale === "zh" ? (Object.hasOwn(PART_ZH, key) ? PART_ZH[key] : key.replace(/_/g, " ")) : key.replace(/_/g, " ");
const countParts = (map: Record<string, number>, locale: Locale = "en"): Part[] =>
  Object.entries(map).map(([k, count]) => ({
    label: partLabel(k, locale),
    value: formatDecimal(count, 3),
    title: k,
  }));
const grp = (parts: Part[], title: string | null = null): PartGroup => ({ title, parts });
const dec = (n: number) => formatDecimal(n, 0);

export function dimensionParts(key: DimensionKey, dimensions: Dimensions, locale: Locale = "en"): PartGroup[] {
  const L = (zh: string, en: string) => tr(locale, zh, en);
  switch (key) {
    case "throughput": {
      const d = dimensions.throughput;
      return [
        grp([
          { label: L("已落地", "landed"), value: dec(d.landed) },
          {
            label: L("开放时长（小时）", "open hours"),
            value: d.open_hours.toLocaleString("en-US", {
              minimumFractionDigits: 1,
              maximumFractionDigits: 1,
            }),
            title: String(d.open_hours),
          },
        ]),
      ];
    }
    case "lead_time":
      return [
        grp([
          {
            label: "p90",
            value: formatSpan(dimensions.lead_time.p90),
            title: msTitle(dimensions.lead_time.p90),
          },
        ]),
      ];
    case "report_to_live": {
      const d = dimensions.report_to_live;
      return [
        grp([
          { label: "p90", value: formatSpan(d.p90), title: msTitle(d.p90) },
          {
            label: L("尚未上线", "not live yet"),
            value: dec(d.not_live),
            title: L("尚无部署上线的落地任务，未计入分位统计", "Landings with no deploy since: left out of the figures"),
          },
        ]),
      ];
    }
    case "first_pass": {
      const d = dimensions.first_pass;
      return [
        grp([
          {
            label: L("一次通过", "first pass"),
            value: L(`${dec(d.first_pass)} / ${dec(d.n)}`, `${dec(d.first_pass)} of ${dec(d.n)}`),
          },
        ]),
      ];
    }
    case "rework":
      return [
        grp([{ label: L("打回次数", "send-backs"), value: dec(dimensions.rework.send_backs) }]),
        grp(countParts(dimensions.rework.by_verdict, locale), L("按门禁结论", "by verdict")),
      ];
    case "autonomy":
      return [
        grp([{ label: L("人工介入", "interventions"), value: dec(dimensions.autonomy.interventions) }]),
        grp(countParts(dimensions.autonomy.by_kind, locale), L("按类型", "by kind")),
      ];
    case "reliability":
      return [
        grp([{ label: L("异常事件", "events"), value: dec(dimensions.reliability.events) }]),
        grp(countParts(dimensions.reliability.by_kind, locale), L("按类型", "by kind")),
      ];
    case "cost": {
      const d = dimensions.cost;
      const hasPg = d.usd_per_landing !== null || d.pg_tokens > 0 || (d.usd_total ?? 0) > 0;
      const baseParts: Part[] = hasPg
        ? [
            ...(d.usd_total !== null ? [{ label: L("窗口总花费", "window spend"), value: formatUsd(d.usd_total) }] : []),
            ...(d.pg_tokens > 0 ? [{ label: L("PG Token", "PG tokens"), value: compactCount(d.pg_tokens), title: `${dec(d.pg_tokens)} tokens` }] : []),
            ...(d.unpriced_tokens > 0 ? [{ label: L("未定价 Token", "unpriced tokens"), value: compactCount(d.unpriced_tokens) }] : []),
          ]
        : [{ label: "Token", value: compactCount(d.tokens), title: `${dec(d.tokens)} tokens` }];
      baseParts.push(
        { label: L("门禁耗时", "gate time"), value: formatSpan(d.gate_ms), title: msTitle(d.gate_ms) },
        { label: L("单次落地门禁耗时", "gate time per landing"), value: formatSpan(d.gate_ms_per_landed), title: msTitle(d.gate_ms_per_landed) },
      );
      const modelParts = Object.entries(d.by_model).map(([model, e]) => ({
        label: model,
        value: modelCostText(e.tokens, e.per_landed),
        title: modelCostTitle(model, e.tokens, e.per_landed),
      }));
      return modelParts.length > 0 ? [grp(baseParts), grp(modelParts, L("按模型", "by model"))] : [grp(baseParts)];
    }
    case "gate_time": {
      const d = dimensions.gate_time;
      return [
        grp([
          { label: L("门禁次数", "runs"), value: dec(d.runs), title: gateRunsText(d) },
          { label: L("手动触发", "the owner's"), value: dec(d.owner_runs) },
          { label: L("任务触发", "tasks'"), value: dec(d.task_runs) },
          {
            label: L("未定论耗时", "decided nothing"),
            value: L(
              `${formatSpan(d.undecided_ms)} · ${dec(d.undecided_runs)} 次`,
              `${formatSpan(d.undecided_ms)} · ${dec(d.undecided_runs)} ${d.undecided_runs === 1 ? "run" : "runs"}`,
            ),
            title: L(
              `总耗时 ${msTitle(d.total_ms)} 中占 ${msTitle(d.undecided_ms)}（aborted / no_room / host_fault / stale）`,
              `${msTitle(d.undecided_ms)} of ${msTitle(d.total_ms)}: aborted, no_room, host_fault or stale`,
            ),
          },
        ]),
      ];
    }
  }
}

export function gateRunsText(d: Pick<GateTime, "runs" | "owner_runs">): string {
  const runs = `${dec(d.runs)} gate ${d.runs === 1 ? "run" : "runs"}`;
  if (d.owner_runs <= 0) return `${runs}, none the owner's`;
  if (d.runs === 1 && d.owner_runs === 1) return `${runs}, the owner's`;
  return `${runs}, ${dec(d.owner_runs)} of them the owner's`;
}

export const scopeLabel = (
  scope: Pick<ScorecardScope, "scope" | "mission">,
  locale: Locale = "en",
): string =>
  scope.scope === "fleet"
    ? tr(locale, "全舰队", "Fleet")
    : scope.mission === null
      ? tr(locale, "任务", "Mission")
      : tr(locale, `任务 #${scope.mission}`, `Mission #${scope.mission}`);
