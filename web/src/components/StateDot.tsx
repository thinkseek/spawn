import type { SessionState } from "../api";
import { cx, useLocale, type Locale } from "./ui";

/**
 * One state palette for the whole app. Color carries meaning only:
 * working is healthy (green), waiting needs nothing yet (blue), blocked needs
 * attention (amber), completed and unknown are neutral.
 */
const TONE: Record<
  SessionState,
  { dot: string; badge: string; pulse: boolean; label: Record<Locale, string> }
> = {
  working: {
    dot: "bg-success",
    badge: "bg-ok-tint text-success ring-success/25",
    pulse: true,
    label: { zh: "运行中", en: "Working" },
  },
  waiting: {
    dot: "bg-info",
    badge: "bg-info-tint text-info ring-info/25",
    pulse: false,
    label: { zh: "等待中", en: "Waiting" },
  },
  blocked: {
    dot: "bg-warning",
    badge: "bg-wait-tint text-warning ring-warning/25",
    pulse: false,
    label: { zh: "受阻", en: "Blocked" },
  },
  completed: {
    dot: "bg-muted-foreground",
    badge: "bg-muted text-muted-foreground ring-surface-border",
    pulse: false,
    label: { zh: "已完成", en: "Completed" },
  },
  unknown: {
    dot: "bg-faint-foreground",
    badge: "bg-muted text-faint-foreground ring-surface-border",
    pulse: false,
    label: { zh: "未知", en: "Unknown" },
  },
};

export function stateLabel(state: SessionState, locale: Locale = "en"): string {
  return TONE[state].label[locale];
}

export function StateDot({
  state,
  size = "md",
  pulse,
}: {
  state: SessionState;
  size?: "sm" | "md";
  pulse?: boolean;
}) {
  const tone = TONE[state];
  const shouldPulse = pulse ?? tone.pulse;
  return (
    <span
      aria-hidden="true"
      className={cx(
        "inline-block shrink-0 rounded-full",
        size === "sm" ? "size-1.5" : "size-2",
        tone.dot,
        shouldPulse && "animate-spawn-pulse",
      )}
    />
  );
}

export function StateBadge({
  state,
  size = "sm",
  pulse,
}: {
  state: SessionState;
  size?: "sm" | "md";
  pulse?: boolean;
}) {
  const { locale } = useLocale();
  const tone = TONE[state];
  return (
    <span
      className={cx(
        "inline-flex shrink-0 items-center rounded-md font-medium ring-1 ring-inset",
        size === "md"
          ? "h-7 gap-2 px-2.5 text-label"
          : "h-5 gap-1.5 px-1.5 text-caption",
        tone.badge,
      )}
    >
      <StateDot state={state} size={size === "md" ? "md" : "sm"} pulse={pulse} />
      {tone.label[locale]}
    </span>
  );
}
