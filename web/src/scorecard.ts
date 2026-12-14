// Read model and formatting helpers for `/api/scorecard`.
import { readApi } from "./api";
import { compactCount } from "./format.ts";
import { tr, type Locale } from "./i18n.ts";
import { formatCost, formatDecimal, modelCostText, modelCostTitle } from "./scorecardFormat.ts";
import { normalizeSystemFriction, type SystemFriction } from "./systemFriction.ts";
import { tokenReachOf } from "./tokenReach.ts";
import {
  readObject as object,
  readList as list,
  readText as text,
  readNumber as number,
  readOptionalNumber as optionalNumber,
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

export interface DimensionBase {
  value: number | null;
  n: number;
  enough: boolean;
  better: Better;
  previous: number | null;
  trend: Trend | null;
}
export interface Throughput extends DimensionBase {
  landed: number;
  open_hours: number;
}
export interface LeadTime extends DimensionBase {
  p90: number | null;
}
export interface ReportToLive extends DimensionBase {
  p90: number | null;
  not_live: number;
}
export interface FirstPass extends DimensionBase {
  first_pass: number;
}
export interface Rework extends DimensionBase {
  send_backs: number;
  by_verdict: Record<string, number>;
}
export interface Autonomy extends DimensionBase {
  interventions: number;
  by_kind: Record<string, number>;
}
export interface Reliability extends DimensionBase {
  events: number;
  by_kind: Record<string, number>;
}
export interface ModelCost {
  tokens: number;
  per_landed: number | null;
}
export interface Cost extends DimensionBase {
  tokens: number;
  by_model: Record<string, ModelCost>;
  gate_ms: number;
  gate_ms_per_landed: number | null;
}
export interface GateTime extends DimensionBase {
  runs: number;
  task_runs: number;
  owner_runs: number;
  total_ms: number;
  undecided_ms: number;
  undecided_runs: number;
}
export interface Dimensions {
  throughput: Throughput;
  lead_time: LeadTime;
  report_to_live: ReportToLive;
  first_pass: FirstPass;
  rework: Rework;
  autonomy: Autonomy;
  reliability: Reliability;
  cost: Cost;
  gate_time: GateTime;
}
export interface ScorecardDay {
  day: string;
  dimensions: Dimensions;
}
export interface ScorecardScope {
  scope: "fleet" | "mission";
  mission: number | null;
  dimensions: Dimensions;
  systemFriction: SystemFriction;
  days: ScorecardDay[];
}
export interface Scorecard {
  since_ms: number | null;
  until_ms: number | null;
  previous_since_ms: number | null;
  min_n: number;
  settling: boolean;
  tokens_short: "window" | "previous" | null;
  tokens_from_ms: number | null;
  owner_runs_from_ms: number | null | undefined;
  scopes: ScorecardScope[];
}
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

function counts(value: unknown): Record<string, number> {
  const out: Record<string, number> = {};
  for (const [k, c] of Object.entries(object(value))) out[k] = number(c);
  return out;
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

function normalizeBase(raw: JsonObject, key: DimensionKey): DimensionBase {
  const enough = raw.enough === true;
  const trend = raw.trend;
  return {
    value: enough ? optionalNumber(raw.value) : null,
    n: number(raw.n),
    enough,
    better: raw.better === "higher" || raw.better === "lower" ? raw.better : DEFAULT_BETTER[key],
    previous: optionalNumber(raw.previous),
    trend: trend === "better" || trend === "worse" || trend === "same" ? trend : null,
  };
}

export function normalizeDimensions(value: unknown): Dimensions {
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
    throughput: {
      ...base("throughput"),
      landed: number(tp.landed),
      open_hours: number(tp.open_hours),
    },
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
      by_verdict: counts(rw.by_verdict),
    },
    autonomy: {
      ...base("autonomy"),
      interventions: number(au.interventions),
      by_kind: counts(au.by_kind),
    },
    reliability: {
      ...base("reliability"),
      events: number(rel.events),
      by_kind: counts(rel.by_kind),
    },
    cost: {
      ...base("cost"),
      tokens: number(cost.tokens),
      by_model: byModel,
      gate_ms: number(cost.gate_ms),
      gate_ms_per_landed: perLanding("cost", cost.gate_ms_per_landed),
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

export function normalizeScorecard(value: unknown): Scorecard {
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
      return {
        scope: s.scope === "mission" ? "mission" : "fleet",
        mission: optionalNumber(s.mission),
        dimensions: normalizeDimensions(s.dimensions),
        systemFriction: normalizeSystemFriction(s.system_friction),
        days: list(s.days).map((d) => {
          const rd = object(d);
          return { day: text(rd.day), dimensions: normalizeDimensions(rd.dimensions) };
        }),
      };
    }),
  };
}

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

export const DIMENSION_INFO: Record<DimensionKey, DimensionInfo> = {
  throughput: {
    label: { zh: "吞吐", en: "Throughput" },
    unit: { zh: "每开放小时落地数", en: "landings per open hour" },
  },
  lead_time: {
    label: { zh: "交付周期", en: "Lead time" },
    unit: { zh: "每次落地", en: "per landing" },
  },
  report_to_live: {
    label: { zh: "报告到上线", en: "Report to live" },
    unit: { zh: "每次落地", en: "per landing" },
  },
  first_pass: {
    label: { zh: "一次通过率", en: "First pass" },
    unit: { zh: "落地中一次通过", en: "of landings, first pass" },
  },
  rework: {
    label: { zh: "返工", en: "Rework" },
    unit: { zh: "每次落地退回次数", en: "send-backs per landing" },
  },
  autonomy: {
    label: { zh: "自治度", en: "Autonomy" },
    unit: { zh: "每次落地人工干预", en: "interventions per landing" },
  },
  reliability: {
    label: { zh: "可靠性", en: "Reliability" },
    unit: { zh: "每次落地故障事件", en: "events per landing" },
  },
  cost: {
    label: { zh: "成本", en: "Cost" },
    unit: { zh: "每次落地 token", en: "tokens per landing" },
  },
  gate_time: {
    label: { zh: "门禁耗时", en: "Gate time" },
    unit: { zh: "每次门禁运行", en: "per gate run" },
  },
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
  switch (key) {
    case "lead_time":
    case "report_to_live":
    case "gate_time":
      return formatSpan(value);
    case "first_pass":
      return `${formatDecimal(value * 100, 1)}%`;
    case "throughput":
      return `${formatDecimal(value, 3)}/h`;
    case "cost":
      return formatCost(value);
    case "rework":
    case "autonomy":
    case "reliability":
      return formatDecimal(value, 3);
  }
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

export const partLabel = (key: string): string => key.replace(/_/g, " ");
const countParts = (map: Record<string, number>): Part[] =>
  Object.entries(map).map(([k, count]) => ({
    label: partLabel(k),
    value: formatDecimal(count, 3),
    title: k,
  }));

export function dimensionParts(key: DimensionKey, dimensions: Dimensions): PartGroup[] {
  switch (key) {
    case "throughput": {
      const d = dimensions.throughput;
      return [
        {
          title: null,
          parts: [
            { label: "landed", value: formatDecimal(d.landed, 0) },
            {
              label: "open hours",
              value: d.open_hours.toLocaleString("en-US", {
                minimumFractionDigits: 1,
                maximumFractionDigits: 1,
              }),
              title: String(d.open_hours),
            },
          ],
        },
      ];
    }
    case "lead_time":
      return [
        {
          title: null,
          parts: [
            {
              label: "p90",
              value: formatSpan(dimensions.lead_time.p90),
              title: msTitle(dimensions.lead_time.p90),
            },
          ],
        },
      ];
    case "report_to_live": {
      const d = dimensions.report_to_live;
      return [
        {
          title: null,
          parts: [
            { label: "p90", value: formatSpan(d.p90), title: msTitle(d.p90) },
            {
              label: "not live yet",
              value: formatDecimal(d.not_live, 0),
              title: "Landings with no deploy since: left out of the figures",
            },
          ],
        },
      ];
    }
    case "first_pass": {
      const d = dimensions.first_pass;
      return [
        {
          title: null,
          parts: [
            {
              label: "first pass",
              value: `${formatDecimal(d.first_pass, 0)} of ${formatDecimal(d.n, 0)}`,
            },
          ],
        },
      ];
    }
    case "rework":
      return [
        {
          title: null,
          parts: [{ label: "send-backs", value: formatDecimal(dimensions.rework.send_backs, 0) }],
        },
        { title: "by verdict", parts: countParts(dimensions.rework.by_verdict) },
      ];
    case "autonomy":
      return [
        {
          title: null,
          parts: [
            { label: "interventions", value: formatDecimal(dimensions.autonomy.interventions, 0) },
          ],
        },
        { title: "by kind", parts: countParts(dimensions.autonomy.by_kind) },
      ];
    case "reliability":
      return [
        {
          title: null,
          parts: [{ label: "events", value: formatDecimal(dimensions.reliability.events, 0) }],
        },
        { title: "by kind", parts: countParts(dimensions.reliability.by_kind) },
      ];
    case "cost": {
      const d = dimensions.cost;
      return [
        {
          title: null,
          parts: [
            {
              label: "tokens",
              value: compactCount(d.tokens),
              title: `${formatDecimal(d.tokens, 0)} tokens`,
            },
            { label: "gate time", value: formatSpan(d.gate_ms), title: msTitle(d.gate_ms) },
            {
              label: "gate time per landing",
              value: formatSpan(d.gate_ms_per_landed),
              title: msTitle(d.gate_ms_per_landed),
            },
          ],
        },
        {
          title: "by model",
          parts: Object.entries(d.by_model).map(([model, e]) => ({
            label: model,
            value: modelCostText(e.tokens, e.per_landed),
            title: modelCostTitle(model, e.tokens, e.per_landed),
          })),
        },
      ];
    }
    case "gate_time": {
      const d = dimensions.gate_time;
      return [
        {
          title: null,
          parts: [
            { label: "runs", value: formatDecimal(d.runs, 0), title: gateRunsText(d) },
            { label: "the owner's", value: formatDecimal(d.owner_runs, 0) },
            { label: "tasks'", value: formatDecimal(d.task_runs, 0) },
            {
              label: "decided nothing",
              value: `${formatSpan(d.undecided_ms)} · ${formatDecimal(d.undecided_runs, 0)} ${d.undecided_runs === 1 ? "run" : "runs"}`,
              title: `${msTitle(d.undecided_ms)} of ${msTitle(d.total_ms)}: aborted, no_room, host_fault or stale`,
            },
          ],
        },
      ];
    }
  }
}

export function gateRunsText(d: Pick<GateTime, "runs" | "owner_runs">): string {
  const runs = `${formatDecimal(d.runs, 0)} gate ${d.runs === 1 ? "run" : "runs"}`;
  if (d.owner_runs <= 0) return `${runs}, none the owner's`;
  if (d.runs === 1 && d.owner_runs === 1) return `${runs}, the owner's`;
  return `${runs}, ${formatDecimal(d.owner_runs, 0)} of them the owner's`;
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
