import { Check, Copy, Hourglass, ListChecks, Sparkles, Wrench } from "lucide-react";
import { useState, type ReactNode } from "react";

import { copyText } from "../../clipboard";
import { principalWords } from "../../commands";
import type { FleetAgent, FleetState, Role } from "../../fleet";
import { ROLE_LABEL, jobsText, judgeKind, onOwnJob, percent, sessionState } from "../../fleet";
import { currentToolText } from "../../home";
import type { StatusWords } from "../../agentStatus";
import { StateBadge, StateDot } from "../StateDot";
import { FOCUS_RING, cx, tr, useLocale } from "../ui";

/** Who decided a state. Jev (the model) is violet; the rules are neutral. */
export function JudgeBadge({
  judge,
  compact = false,
}: {
  judge: string | null | undefined;
  compact?: boolean;
}) {
  const { locale } = useLocale();
  const kind = judgeKind(judge);
  const style = {
    jev: {
      className: "bg-judge-tint text-jev ring-jev/30",
      icon: <Sparkles size={11} />,
      label: "Jev",
      title: tr(locale, "由模型判断（Jev）给出", "Decided by Jev, the model judge"),
    },
    rules: {
      className: "bg-muted text-muted-foreground ring-surface-border",
      icon: <ListChecks size={11} />,
      label: tr(locale, "规则", "Rules"),
      title: tr(locale, "由确定性规则判定", "Settled by the deterministic rules"),
    },
    other: {
      className: "bg-transparent text-faint-foreground ring-surface-border",
      icon: null,
      label: judge || "—",
      title: judge ? `${tr(locale, "判断方", "Judge")}: ${judge}` : tr(locale, "尚无判断", "No judgement yet"),
    },
  }[kind];
  return (
    <span
      title={style.title}
      className={cx(
        "inline-flex h-5 shrink-0 items-center gap-1 rounded-md px-1.5 text-micro font-medium ring-1 ring-inset",
        style.className,
      )}
    >
      {style.icon}
      {!compact || !style.icon ? style.label : null}
    </span>
  );
}

const ROLE_STYLE: Record<Role, string> = {
  supervisor: "bg-foreground/[0.08] text-foreground ring-border-strong",
  worker: "bg-muted text-muted-foreground ring-surface-border",
  rsi: "bg-chart-line/[0.06] text-muted-foreground ring-surface-border",
};

const ROLE_ZH: Record<Role, string> = {
  supervisor: "主控",
  worker: "工作者",
  rsi: "RSI",
};

export function RoleBadge({ role }: { role: Role }) {
  const { locale } = useLocale();
  return (
    <span
      className={cx(
        "inline-flex h-[18px] shrink-0 items-center rounded px-1.5 text-micro font-medium uppercase tracking-[0.06em] ring-1 ring-inset",
        ROLE_STYLE[role],
      )}
    >
      {locale === "zh" ? ROLE_ZH[role] : ROLE_LABEL[role]}
    </span>
  );
}

export function FleetStateBadge({
  state,
  size,
  pulse,
}: {
  state: FleetState;
  size?: "sm" | "md";
  pulse?: boolean;
}) {
  return <StateBadge state={sessionState(state)} size={size} pulse={pulse} />;
}

export function FleetStateDot({
  state,
  size,
  pulse,
}: {
  state: FleetState;
  size?: "sm" | "md";
  pulse?: boolean;
}) {
  return <StateDot state={sessionState(state)} size={size} pulse={pulse} />;
}

const STATUS_TONE: Record<StatusWords["tone"], { badge: string; dot: string }> = {
  success: {
    badge: "bg-ok-tint text-success ring-success/25",
    dot: "bg-success",
  },
  info: {
    badge: "bg-info-tint text-info ring-info/25",
    dot: "bg-info",
  },
  warning: {
    badge: "bg-wait-tint text-warning ring-warning/25",
    dot: "bg-warning",
  },
  muted: {
    badge: "bg-muted text-muted-foreground ring-surface-border",
    dot: "bg-muted-foreground",
  },
};

/** The agent's one status pill: one of the four labels in its tone
 * (agentStatus.ts `statusWords`), pulsing while it works; its reason and
 * next action are written beside it, never a second badge. */
export function StatusPill({ words, pulse, title }: { words: StatusWords; pulse: boolean; title?: string }) {
  const tone = STATUS_TONE[words.tone];
  return (
    <span
      title={title}
      className={cx(
        "inline-flex h-5 shrink-0 items-center gap-1 rounded px-1.5 text-micro font-medium ring-1 ring-inset",
        tone.badge,
      )}
    >
      <span aria-hidden="true" className={cx("size-1.5 rounded-full", tone.dot, pulse && "animate-spawn-pulse")} />
      {words.label}
    </span>
  );
}

/**
 * A 0..1 risk score as a short bar. It turns amber past one half and red
 * past four fifths, because the score only matters when it is high.
 */
export function Meter({
  label,
  value,
  className,
}: {
  label: ReactNode;
  value: number | null;
  className?: string;
}) {
  const fraction = value == null ? 0 : Math.max(0, Math.min(1, value));
  const tone =
    value == null
      ? "bg-faint-foreground"
      : fraction >= 0.8
        ? "bg-destructive"
        : fraction >= 0.5
          ? "bg-warning"
          : "bg-muted-foreground";
  return (
    <div className={cx("min-w-0", className)}>
      <div className="flex items-baseline justify-between gap-2 text-caption">
        <span className="text-muted-foreground">{label}</span>
        <span className="tnum font-medium text-foreground">
          {percent(value)}
        </span>
      </div>
      <div className="mt-1 h-1 overflow-hidden rounded-full bg-muted">
        <div
          className={cx("h-full rounded-full", tone)}
          style={{ width: `${fraction * 100}%` }}
        />
      </div>
    </div>
  );
}

/** Small label/value pair for dense fact rows. */
export function Fact({
  label,
  children,
  mono = false,
  className,
}: {
  label: ReactNode;
  children: ReactNode;
  mono?: boolean;
  className?: string;
}) {
  return (
    <div className={cx("min-w-0", className)}>
      <div className="text-micro text-faint-foreground">{label}</div>
      <div
        className={cx(
          "truncate text-caption text-foreground",
          mono && "font-mono",
        )}
      >
        {children}
      </div>
    </div>
  );
}

/** Uppercase section label used inside cards. */
export function SectionLabel({
  children,
  trailing,
}: {
  children: ReactNode;
  trailing?: ReactNode;
}) {
  return (
    <div className="flex items-center gap-2 text-micro font-medium uppercase tracking-[0.08em] text-faint-foreground">
      {children}
      {trailing && (
        <span className="ml-auto normal-case tracking-normal">{trailing}</span>
      )}
    </div>
  );
}

/** One line for "what is it doing right now": its open tool; else, when the
 * rules judged it waiting at its prompt on a background job of its own, that
 * job and its age (`job`); else its latest event. */
export function doingNow(agent: FleetAgent): {
  label: string;
  tool: boolean;
  job: boolean;
  at: number | null;
} {
  const activity = agent.activity;
  const tool = currentToolText(activity);
  if (tool) {
    return { label: tool, tool: true, job: false, at: activity.last_event_at_ms };
  }
  const jobs = onOwnJob(agent) ? jobsText(activity.jobs) : null;
  if (jobs) {
    return { label: `background job: ${jobs}`, tool: false, job: true, at: activity.last_event_at_ms };
  }
  return {
    label: activity.last_event_name ?? "—",
    tool: false,
    job: false,
    at: activity.last_event_at_ms,
  };
}

/** The icon of "doing now": a tool, or a background job. */
export function DoingIcon({ now, size = 12 }: { now: { tool: boolean; job: boolean }; size?: number }) {
  if (now.tool) return <Wrench size={size} className="shrink-0 text-success" />;
  if (now.job) return <Hourglass size={size} className="shrink-0 text-success" />;
  return null;
}

export function PrincipalBadge({ principal }: { principal: string }) {
  const { locale } = useLocale();
  const cls =
    principal === "human"
      ? "bg-wait-tint text-warning ring-warning/30"
      : principal === "spawn_supervisor"
        ? "bg-foreground/[0.07] text-foreground ring-border-strong"
        : "bg-muted text-muted-foreground ring-surface-border";
  return (
    <span
      title={principal}
      className={cx(
        "inline-flex h-5 shrink-0 items-center rounded-md px-1.5 text-micro font-medium ring-1 ring-inset",
        cls,
      )}
    >
      {principalWords(principal, locale)}
    </span>
  );
}

export function CopyIds({ agentId, sessionId }: { agentId: string; sessionId: string }) {
  const { locale } = useLocale();
  const [copied, setCopied] = useState<"copied" | "failed" | null>(null);
  const ids = [agentId, sessionId].filter(Boolean).join(" ");
  return (
    <span className="inline-flex shrink-0 items-center">
      <button
        type="button"
        onClick={() =>
          void copyText(ids).then((ok) => {
            setCopied(ok ? "copied" : "failed");
            window.setTimeout(() => setCopied(null), 1_500);
          })
        }
        title={
          copied === "failed"
            ? tr(locale, `复制失败，请手动选择：${ids}`, `Could not copy; select them: ${ids}`)
            : tr(locale, `复制 ID：${ids}`, `Copy the ids: ${ids}`)
        }
        aria-label={tr(locale, "复制 Agent 与会话 ID", "Copy the agent and session ids")}
        className={cx(
          "inline-flex h-6 shrink-0 items-center gap-1 rounded-chip px-1 text-micro text-faint-foreground hover:bg-surface-hover hover:text-foreground",
          FOCUS_RING,
        )}
      >
        {copied === "copied" ? (
          <Check size={11} aria-hidden="true" />
        ) : (
          <Copy size={11} aria-hidden="true" />
        )}
        {copied === "copied" ? (
          <span>{tr(locale, "已复制", "Copied")}</span>
        ) : copied === "failed" ? (
          <span className="text-destructive">{tr(locale, "未复制", "Not copied")}</span>
        ) : null}
      </button>
    </span>
  );
}
