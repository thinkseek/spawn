import { cx, trKey, useLocale, type Locale } from "../ui";

/** Badge colours of a gate verdict: tinted fill, text and inset ring, and
 * its dot. */
interface VerdictStyle {
  badge: string;
  dot: string;
}

const SUCCESS: VerdictStyle = { badge: "bg-ok-tint text-success ring-success/25", dot: "bg-success" };
const WARNING: VerdictStyle = { badge: "bg-wait-tint text-warning ring-warning/25", dot: "bg-warning" };
const DESTRUCTIVE: VerdictStyle = { badge: "bg-fail-tint text-destructive ring-destructive/25", dot: "bg-destructive" };
const INFO: VerdictStyle = { badge: "bg-info-tint text-info ring-info/25", dot: "bg-info" };
const MUTED: VerdictStyle = { badge: "bg-muted text-muted-foreground ring-surface-border", dot: "bg-muted-foreground" };
const FALLBACK: VerdictStyle = { badge: "bg-muted text-faint-foreground ring-surface-border", dot: "bg-faint-foreground" };

/** Gate verdicts (task.gated). */
const VERDICT: Record<string, VerdictStyle> = {
  accepted: SUCCESS,
  rejected: DESTRUCTIVE,
  aborted: MUTED,
  conflict: WARNING,
  // Sent back because main moved under it: not a rejection.
  incompatible: WARNING,
  stale: MUTED,
  no_room: MUTED,
  // The gate failed because the host did (the test database): the host's
  // verdict, not the work's. Not counted; judged again after a backoff.
  host_fault: INFO,
};

const VERDICT_LABELS: Record<string, [string, string]> = {
  accepted: ["通过", "accepted"],
  rejected: ["拒绝", "rejected"],
  aborted: ["中止", "aborted"],
  conflict: ["冲突", "conflict"],
  incompatible: ["基线冲突", "incompatible"],
  stale: ["已过期", "stale"],
  no_room: ["无并发槽位", "no_room"],
  host_fault: ["主机故障", "host_fault"],
};

export const verdictLabel = (verdict: string, locale: Locale): string =>
  trKey(locale, VERDICT_LABELS, verdict);

export function VerdictBadge({ verdict }: { verdict: string }) {
  const { locale } = useLocale();
  const style = VERDICT[verdict] ?? FALLBACK;
  return (
    <span
      className={cx(
        "inline-flex h-5 shrink-0 items-center gap-1.5 rounded-md px-1.5 text-caption font-medium ring-1 ring-inset",
        style.badge,
      )}
    >
      <span aria-hidden="true" className={cx("inline-block size-1.5 shrink-0 rounded-full", style.dot)} />
      {verdictLabel(verdict, locale)}
    </span>
  );
}

/** Format a metric value with a unit, keeping three significant digits. */
export function formatMetric(value: number | null, unit: string): string {
  if (value === null || !Number.isFinite(value)) return "—";
  const magnitude = Math.abs(value);
  const digits = magnitude >= 100 ? 0 : magnitude >= 10 ? 1 : 2;
  const shown = value.toLocaleString("en-US", {
    maximumFractionDigits: digits,
  });
  return unit ? `${shown} ${unit}` : shown;
}

/** Number part of a metric, without the unit. */
export function formatNumber(value: number | null): string {
  return formatMetric(value, "");
}
