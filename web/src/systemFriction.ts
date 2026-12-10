// The system friction book (objective 680), shared by the scorecard and the
// grading API: what the system cost, never folded into a first pass or a
// grade.
//
// Foundation level on purpose. Both read models and the panel that draws them
// import these types, decoders and words, so this module must sit below both
// the scorecard's own formatters and the grading read model: it imports the
// locale type and nothing else, and only upward modules import it. node tests
// it directly (web/test/scorecardFormat.test.ts).

import type { Locale } from "./i18n.ts";

/** A plain number with at most `digits` decimals, grouped: 2,033.333. The
 * scorecard's own formatter (scorecardFormat.ts) reads the same, at a layer
 * this one cannot import from: the friction book is the foundation, so it
 * keeps the rule it needs and never depends on a page's module. */
function formatDecimal(value: number | null, digits = 3): string {
  if (value === null || !Number.isFinite(value)) return "—";
  return value.toLocaleString("en-US", { maximumFractionDigits: digits });
}

/** Every friction bucket the server can name, in its own wire order. */
export const FRICTION_BUCKETS = [
  "handoff_schema_reject",
  "data_affinity_miss",
  "lease_or_patch_cap",
  "prompt_safety_trip",
  "controller_host_fault",
  "infra_retry_jitter",
] as const;
export type FrictionBucketKey = (typeof FRICTION_BUCKETS)[number];

/** A bucket this build does not know still renders, under its own label. */
export type FrictionBucketId = FrictionBucketKey | "unknown";

/** One bucket's share of the book. */
export interface FrictionBucketTotal {
  bucket: FrictionBucketId;
  incidents: number;
  affected_tasks: number;
  wasted_secs: number;
}

/** The system's book: what it cost, and the tasks it hit. */
export interface SystemFriction {
  incidents: number;
  /** Tasks that met at least one incident. */
  affected_tasks: number;
  /** Of those, the tasks the record judged: the tax's numerator. */
  judged_affected_tasks: number;
  wasted_secs: number;
  /** Tasks the record judged: the tax's denominator. */
  judged_tasks: number;
  /** Share of judged tasks that met friction, 0..1; null with none judged. */
  tax: number | null;
  /** The Top-N buckets, most incidents first. */
  top: FrictionBucketTotal[];
}

/** An empty book: no incident, and no rate without a judged task. */
export function emptySystemFriction(): SystemFriction {
  return {
    incidents: 0,
    affected_tasks: 0,
    judged_affected_tasks: 0,
    wasted_secs: 0,
    judged_tasks: 0,
    tax: null,
    top: [],
  };
}

function wholeCount(value: unknown): number {
  return typeof value === "number" && Number.isFinite(value) ? Math.max(0, Math.trunc(value)) : 0;
}

function frictionBucketId(value: unknown): FrictionBucketId {
  if (typeof value !== "string") return "unknown";
  return (FRICTION_BUCKETS as readonly string[]).includes(value)
    ? (value as FrictionBucketKey)
    : "unknown";
}

function objectOrEmpty(value: unknown): Record<string, unknown> {
  return value !== null && typeof value === "object" ? (value as Record<string, unknown>) : {};
}

/** A server's `system_friction` (or nothing) as this model reads it: every
 * count a whole number from zero, the tax a rate in `[0, 1]` only when the
 * server names at least one judged task, and every bucket it lists kept. */
export function normalizeSystemFriction(value: unknown): SystemFriction {
  const raw = objectOrEmpty(value);
  const judged = wholeCount(raw.judged_tasks);
  const tax = raw.tax;
  const top: FrictionBucketTotal[] = Array.isArray(raw.top)
    ? raw.top.flatMap((entry) => {
        const row = objectOrEmpty(entry);
        if (Object.keys(row).length === 0) return [];
        return [
          {
            bucket: frictionBucketId(row.bucket),
            incidents: wholeCount(row.incidents),
            affected_tasks: wholeCount(row.affected_tasks),
            wasted_secs: wholeCount(row.wasted_secs),
          },
        ];
      })
    : [];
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
    top,
  };
}

/** Whether the book says anything at all: an incident, or a judged task to
 * measure a tax against. A panel with neither has nothing to show. */
export function hasSystemFriction(summary: SystemFriction): boolean {
  return summary.incidents > 0 || summary.judged_tasks > 0;
}

/** A bucket in the page's locale. */
export function frictionBucketLabel(bucket: FrictionBucketId, locale: Locale = "en"): string {
  const words: Record<FrictionBucketId, { zh: string; en: string }> = {
    handoff_schema_reject: { zh: "交接格式拒收", en: "Handoff schema reject" },
    data_affinity_miss: { zh: "数据亲和未命中", en: "Data affinity miss" },
    lease_or_patch_cap: { zh: "租约或补丁上限", en: "Lease or patch cap" },
    prompt_safety_trip: { zh: "提示词安全检查", en: "Prompt safety trip" },
    controller_host_fault: { zh: "控制器主机故障", en: "Controller host fault" },
    infra_retry_jitter: { zh: "基础设施重试抖动", en: "Infra retry jitter" },
    unknown: { zh: "其他摩擦", en: "Other friction" },
  };
  const passage = words[bucket];
  return locale === "zh" ? passage.zh : passage.en;
}

/** Seconds as a short span, the scorecard's own shape: "40s", "12m30s",
 * "5h00m". */
export function formatSeconds(total: number): string {
  const seconds = Math.max(0, Math.round(Number.isFinite(total) ? total : 0));
  if (seconds >= 3600) {
    return `${Math.floor(seconds / 3600)}h${String(Math.floor((seconds % 3600) / 60)).padStart(2, "0")}m`;
  }
  if (seconds >= 60) {
    return `${Math.floor(seconds / 60)}m${String(seconds % 60).padStart(2, "0")}s`;
  }
  return `${seconds}s`;
}

/** The book in one line: the tax, what it hit and what it wasted. Null
 * when no judged task names a rate to give. */
export function systemFrictionText(
  summary: SystemFriction,
  locale: Locale = "en",
): string | null {
  if (summary.tax === null) return null;
  const percent = formatDecimal(summary.tax * 100, 1);
  const wasted = formatSeconds(summary.wasted_secs);
  if (locale === "zh") {
    return `判定任务中 ${percent}% 遇到系统摩擦（${formatDecimal(summary.affected_tasks, 0)} 个受影响，浪费 ${wasted}）`;
  }
  const tasks = `${formatDecimal(summary.affected_tasks, 0)} affected`;
  return `${percent}% of judged tasks met system friction (${tasks}, ${wasted} wasted)`;
}

/** One bucket's line: "Controller host fault · 3 · 2 tasks · 5m00s". */
export function frictionBucketText(total: FrictionBucketTotal, locale: Locale = "en"): string {
  const incidents = formatDecimal(total.incidents, 0);
  const tasks = formatDecimal(total.affected_tasks, 0);
  const wasted = formatSeconds(total.wasted_secs);
  return locale === "zh"
    ? `${incidents} 次 · ${tasks} 个任务 · 浪费 ${wasted}`
    : `${incidents}× · ${tasks} task${total.affected_tasks === 1 ? "" : "s"} · ${wasted}`;
}
