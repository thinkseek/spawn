// System friction book (objective 680), shared by scorecard and grading models.
import type { Locale } from "./i18n.ts";
import { formatDecimal } from "./format.ts";
import { readEnum, readNonNegInt as wholeCount } from "./wire.ts";

export const FRICTION_BUCKETS = [
  "handoff_schema_reject",
  "lease_or_patch_cap",
  "prompt_safety_trip",
  "controller_host_fault",
  "drift_and_stall",
] as const;
export type FrictionBucketKey = (typeof FRICTION_BUCKETS)[number];
export type FrictionBucketId = FrictionBucketKey | "unknown";

export interface FrictionBucketTotal {
  bucket: FrictionBucketId;
  incidents: number;
  affected_tasks: number;
  wasted_secs: number;
  incidents_24h: number | null;
  last_incident_at_ms: number | null;
  latest_sample: string | null;
}

export interface SystemFriction {
  incidents: number;
  affected_tasks: number;
  judged_affected_tasks: number;
  wasted_secs: number;
  judged_tasks: number;
  tax: number | null;
  since_ms: number | null;
  incidents_24h: number | null;
  incidents_7d: number | null;
  affected_tasks_24h: number | null;
  wasted_secs_24h: number | null;
  last_incident_at_ms: number | null;
  top: FrictionBucketTotal[];
}

export const emptySystemFriction = (): SystemFriction => ({
  incidents: 0,
  affected_tasks: 0,
  judged_affected_tasks: 0,
  wasted_secs: 0,
  judged_tasks: 0,
  tax: null,
  since_ms: null,
  incidents_24h: null,
  incidents_7d: null,
  affected_tasks_24h: null,
  wasted_secs_24h: null,
  last_incident_at_ms: null,
  top: [],
});

const optNonNegInt = (v: unknown): number | null =>
  typeof v === "number" && Number.isFinite(v) && v >= 0 ? Math.trunc(v) : null;
const optTs = (v: unknown): number | null =>
  typeof v === "number" && Number.isFinite(v) && v > 0 ? Math.trunc(v) : null;
const optStr = (v: unknown): string | null =>
  typeof v === "string" && v.trim().length > 0 ? v.trim() : null;

const frictionBucketId = (v: unknown): FrictionBucketId =>
  readEnum(v, FRICTION_BUCKETS, "unknown");
const objectOrEmpty = (v: unknown): Record<string, unknown> =>
  v !== null && typeof v === "object" ? (v as Record<string, unknown>) : {};

export function normalizeSystemFriction(value: unknown): SystemFriction {
  const raw = objectOrEmpty(value);
  const judged = wholeCount(raw.judged_tasks);
  const tax = raw.tax;
  const top: FrictionBucketTotal[] = Array.isArray(raw.top)
    ? raw.top.flatMap((entry) => {
        const row = objectOrEmpty(entry);
        return Object.keys(row).length === 0
          ? []
          : [
              {
                bucket: frictionBucketId(row.bucket),
                incidents: wholeCount(row.incidents),
                affected_tasks: wholeCount(row.affected_tasks),
                wasted_secs: wholeCount(row.wasted_secs),
                incidents_24h: optNonNegInt(row.incidents_24h),
                last_incident_at_ms: optTs(row.last_incident_at_ms),
                latest_sample: optStr(row.latest_sample),
              },
            ];
      })
    : [];
  const rawSince = raw.since_ms;
  const since_ms =
    typeof rawSince === "number" && Number.isFinite(rawSince) && rawSince > 0
      ? Math.trunc(rawSince)
      : null;
  return {
    incidents: wholeCount(raw.incidents),
    affected_tasks: wholeCount(raw.affected_tasks),
    judged_affected_tasks: wholeCount(raw.judged_affected_tasks),
    wasted_secs: wholeCount(raw.wasted_secs),
    judged_tasks: judged,
    tax:
      typeof tax === "number" && Number.isFinite(tax) && judged > 0
        ? Math.min(Math.max(tax, 0), 1)
        : null,
    since_ms,
    incidents_24h: optNonNegInt(raw.incidents_24h),
    incidents_7d: optNonNegInt(raw.incidents_7d),
    affected_tasks_24h: optNonNegInt(raw.affected_tasks_24h),
    wasted_secs_24h: optNonNegInt(raw.wasted_secs_24h),
    last_incident_at_ms: optTs(raw.last_incident_at_ms),
    top,
  };
}

export const hasSystemFriction = (s: SystemFriction): boolean =>
  s.incidents > 0 || s.judged_tasks > 0;

const BUCKET_WORDS: Record<FrictionBucketId, { zh: string; en: string }> = {
  handoff_schema_reject: { zh: "交接格式拒收", en: "Handoff schema reject" },
  lease_or_patch_cap: { zh: "合入冲突或补丁上限", en: "Merge conflict or patch cap" },
  prompt_safety_trip: { zh: "提示词安全检查", en: "Prompt safety trip" },
  controller_host_fault: { zh: "控制器主机故障", en: "Controller host fault" },
  drift_and_stall: { zh: "基线漂移或任务停滞", en: "Base drift or stall" },
  unknown: { zh: "其他摩擦", en: "Other friction" },
};

export const frictionBucketLabel = (bucket: FrictionBucketId, locale: Locale = "en"): string =>
  BUCKET_WORDS[bucket][locale];

export function formatSeconds(total: number): string {
  const s = Math.max(0, Math.round(Number.isFinite(total) ? total : 0));
  if (s >= 3600)
    return `${Math.floor(s / 3600)}h${String(Math.floor((s % 3600) / 60)).padStart(2, "0")}m`;
  if (s >= 60) return `${Math.floor(s / 60)}m${String(s % 60).padStart(2, "0")}s`;
  return `${s}s`;
}

export function formatWindowSince(sinceMs: number | null, locale: Locale = "en"): string | null {
  if (sinceMs === null) return null;
  const d = new Date(sinceMs);
  if (Number.isNaN(d.getTime())) return null;
  const mm = String(d.getMonth() + 1).padStart(2, "0");
  const dd = String(d.getDate()).padStart(2, "0");
  return locale === "zh" ? `自 ${mm}-${dd}` : `since ${mm}-${dd}`;
}

export function systemFrictionText(summary: SystemFriction, locale: Locale = "en"): string | null {
  if (summary.tax === null) return null;
  const pct = formatDecimal(summary.tax * 100, 1);
  const affected = formatDecimal(summary.affected_tasks, 0);
  const wasted = formatSeconds(summary.wasted_secs);
  const since = formatWindowSince(summary.since_ms, locale);
  if (locale === "zh") {
    const prefix = since ? `${since} · ` : "";
    return `${prefix}判定任务中 ${pct}% 遇到系统摩擦（${affected} 个受影响，浪费 ${wasted}）`;
  }
  const prefix = since ? `${since} · ` : "";
  return `${prefix}${pct}% of judged tasks met system friction (${affected} affected, ${wasted} wasted)`;
}

export function frictionBucketText(total: FrictionBucketTotal, locale: Locale = "en"): string {
  const incidents = formatDecimal(total.incidents, 0);
  const tasks = formatDecimal(total.affected_tasks, 0);
  const wasted = formatSeconds(total.wasted_secs);
  return locale === "zh"
    ? `${incidents} 次 · ${tasks} 个任务 · 浪费 ${wasted}`
    : `${incidents}× · ${tasks} task${total.affected_tasks === 1 ? "" : "s"} · ${wasted}`;
}
