// Pure scorecard number and note formatters.
import { compactCount, formatDecimal, localDateTime } from "./format.ts";
import type { Locale } from "./i18n.ts";

export { formatDecimal };

export function formatCost(value: number | null): string {
  if (value === null || !Number.isFinite(value)) return "—";
  const shown = formatDecimal(value, Math.abs(value) < 1 ? 3 : 0);
  return value !== 0 && shown === formatDecimal(0) ? `${value < 0 ? "-" : ""}<0.001` : shown;
}

export function modelCostText(tokens: number, perLanded: number | null): string {
  const per =
    perLanded !== null && Number.isFinite(perLanded) && Math.abs(perLanded) >= 1000
      ? compactCount(perLanded)
      : formatCost(perLanded);
  return `${compactCount(tokens)} tokens · ${per} per landing`;
}

export function modelCostTitle(model: string, tokens: number, perLanded: number | null): string {
  const head = `${model}: ${formatDecimal(tokens, 0)} tokens`;
  return perLanded === null ? head : `${head}, ${formatDecimal(perLanded)} per landing`;
}

const gateSpan = (ms: number): string => {
  const minutes = ms / 60_000;
  return Math.round(minutes) < 60 ? `${Math.round(minutes)}m` : `${(minutes / 60).toFixed(1)} h`;
};

const fin = (v: unknown): number => (typeof v === "number" && Number.isFinite(v) ? v : 0);

export interface GateSpending {
  total_ms?: unknown;
  undecided_ms?: unknown;
}

export function undecidedText(
  gate: GateSpending | null | undefined,
  locale: Locale = "en",
): string | null {
  const total = fin(gate?.total_ms);
  if (total <= 0) return null;
  const undecided = Math.min(Math.max(fin(gate?.undecided_ms), 0), total);
  const percent = Math.round((undecided / total) * 100);
  return locale === "zh"
    ? `闸门耗时 ${gateSpan(total)} 中有 ${gateSpan(undecided)} 未得出结论（${percent}%）`
    : `${gateSpan(undecided)} of ${gateSpan(total)} gate time decided nothing (${percent}%)`;
}

export interface ReportToLiveFields {
  value?: unknown;
  n?: unknown;
  not_live?: unknown;
}

export function reportToLiveText(
  dimension: ReportToLiveFields | null | undefined,
  locale: Locale = "en",
): string | null {
  const value = dimension?.value;
  if (typeof value !== "number" || !Number.isFinite(value)) return null;
  const n = fin(dimension?.n);
  const notLive = fin(dimension?.not_live);
  const hours = (value / 3_600_000).toFixed(1);
  if (locale === "zh") {
    const waitingZh = notLive > 0 ? `；${formatDecimal(notLive, 0)} 个尚未上线` : "";
    return `从报告到上线 ${hours} h（${formatDecimal(n, 0)} 次落地${waitingZh}）`;
  }
  const landings = `${formatDecimal(n, 0)} ${n === 1 ? "landing" : "landings"}`;
  const waiting = notLive > 0 ? `; ${formatDecimal(notLive, 0)} not live yet` : "";
  return `${hours} h from report to live (${landings}${waiting})`;
}

export function tileNote(
  key: string,
  dimension: GateSpending | null | undefined,
  locale: Locale = "en",
): string | null {
  if (key === "gate_time") return undecidedText(dimension, locale);
  if (key === "report_to_live")
    return reportToLiveText(dimension as ReportToLiveFields | null | undefined, locale);
  return null;
}

export function ownerRunsNote(
  since_ms: number | null,
  owner_runs_from_ms: number | null,
  locale: Locale = "en",
): string | null {
  if (owner_runs_from_ms === null || !Number.isFinite(owner_runs_from_ms)) {
    return locale === "zh"
      ? "尚未计入负责人评审：没有一条带闸门耗时。"
      : "Owner judgings not counted yet: none carries a gate time.";
  }
  if (since_ms !== null && Number.isFinite(since_ms) && since_ms >= owner_runs_from_ms) return null;
  return locale === "zh"
    ? `负责人评审仅从 ${localDateTime(owner_runs_from_ms)} 起计：更早的没有闸门耗时。`
    : `Owner judgings counted from ${localDateTime(owner_runs_from_ms)} only: earlier ones carry no gate time.`;
}

export const ownerRunsTileNote = (
  key: string,
  since_ms: number | null,
  owner_runs_from_ms: number | null | undefined,
  locale: Locale = "en",
): string | null =>
  key !== "gate_time" || owner_runs_from_ms === undefined
    ? null
    : ownerRunsNote(since_ms, owner_runs_from_ms, locale);

export function settlingNote(card: { settling: boolean }, locale: Locale = "en"): string | null {
  if (card.settling !== true) return null;
  return locale === "zh"
    ? "仍在结算：窗口结束时仍在运行的回合可能还会增加费用。"
    : "Still settling: a turn that was running at the window's end may add to its cost.";
}
