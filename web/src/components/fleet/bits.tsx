import { Check, Copy, Hourglass, ListChecks, Sparkles, Wrench } from "lucide-react";
import { useState, type ReactNode } from "react";

import { copyText } from "../../clipboard";
import { principalWords } from "../../commands";
import type { FleetAgent, FleetState, Role } from "../../fleet";
import { ROLE_LABEL, jobsText, judgeKind, onOwnJob, percent, sessionState } from "../../fleet";
import { currentToolText } from "../../home";
import type { StatusWords } from "../../agentStatus";
import {
  CAPS_LABEL,
  FOCUS_RING,
  ProgressBar,
  StateBadge,
  StateDot,
  TONE_CHIP,
  TONE_DOT,
  cx,
  useLocale,
  type Locale,
  type Tone,
} from "../ui";

const PILL =
  "inline-flex h-5 shrink-0 items-center gap-1 rounded-md px-1.5 text-micro font-medium ring-1 ring-inset";

export function JudgeBadge(p: { judge: string | null | undefined; compact?: boolean }) {
  const { t } = useLocale();
  const kind = judgeKind(p.judge);
  const style =
    kind === "jev"
      ? {
          cls: "bg-judge-tint text-jev ring-jev/30",
          icon: <Sparkles size={11} />,
          label: t("模型", "Model"),
          title: t("由模型判断给出", "Decided by the model judge"),
        }
      : kind === "rules"
        ? {
            cls: "bg-muted text-muted-foreground ring-surface-border",
            icon: <ListChecks size={11} />,
            label: t("规则", "Rules"),
            title: t("由确定性规则判定", "Settled by the deterministic rules"),
          }
        : {
            cls: "bg-transparent text-faint-foreground ring-surface-border",
            icon: null,
            label: p.judge || "—",
            title: p.judge ? `${t("判断方", "Judge")}: ${p.judge}` : t("尚无判断", "No judgement yet"),
          };
  return (
    <span title={style.title} className={cx(PILL, style.cls)}>
      {style.icon}
      {!p.compact || !style.icon ? style.label : null}
    </span>
  );
}

const ROLE_STYLE: Record<Role, string> = {
  supervisor: "bg-foreground/[0.08] text-foreground ring-border-strong",
  node_guardian: "bg-info-tint text-info ring-info/30",
  worker: "bg-muted text-muted-foreground ring-surface-border",
  rsi: "bg-chart-line/[0.06] text-muted-foreground ring-surface-border",
};
const ROLE_ZH: Record<Role, string> = {
  supervisor: "主控",
  node_guardian: "守护",
  worker: "工作者",
  rsi: "自研迭代",
};

export function RoleBadge({ role }: { role: Role }) {
  const { locale } = useLocale();
  return (
    <span
      className={cx(
        "inline-flex h-[18px] shrink-0 items-center rounded px-1.5 text-micro font-medium",
        "uppercase tracking-[0.06em] ring-1 ring-inset",
        ROLE_STYLE[role],
      )}
    >
      {locale === "zh" ? ROLE_ZH[role] : ROLE_LABEL[role]}
    </span>
  );
}

export const FleetStateBadge = (props: {
  state: FleetState;
  size?: "sm" | "md";
  pulse?: boolean;
}) => <StateBadge state={sessionState(props.state)} size={props.size} pulse={props.pulse} />;

export const FleetStateDot = (props: {
  state: FleetState;
  size?: "sm" | "md";
  pulse?: boolean;
}) => <StateDot state={sessionState(props.state)} size={props.size} pulse={props.pulse} />;

const STATUS_MAP: Record<StatusWords["tone"], { tone: Tone; ring: string }> = {
  success: { tone: "ok", ring: "ring-success/25" },
  info: { tone: "info", ring: "ring-info/25" },
  warning: { tone: "warn", ring: "ring-warning/25" },
  muted: { tone: "idle", ring: "ring-surface-border" },
};

export function StatusPill(p: { words: StatusWords; pulse: boolean; title?: string }) {
  const { tone, ring } = STATUS_MAP[p.words.tone];
  return (
    <span title={p.title} className={cx(PILL, "rounded", TONE_CHIP[tone], ring)}>
      <span
        aria-hidden="true"
        className={cx("size-1.5 rounded-full", TONE_DOT[tone], p.pulse && "animate-spawn-pulse")}
      />
      {p.words.label}
    </span>
  );
}

export function Meter(p: { label: ReactNode; value: number | null; className?: string }) {
  const fraction = p.value == null ? 0 : Math.max(0, Math.min(1, p.value));
  const tone =
    p.value == null
      ? "bg-faint-foreground"
      : fraction >= 0.8
        ? "bg-destructive"
        : fraction >= 0.5
          ? "bg-warning"
          : "bg-muted-foreground";
  return (
    <div className={cx("min-w-0", p.className)}>
      <div className="flex items-baseline justify-between gap-2 text-caption">
        <span className="text-muted-foreground">{p.label}</span>
        <span className="tnum font-medium text-foreground">{percent(p.value)}</span>
      </div>
      <ProgressBar pct={fraction * 100} fillClass={tone} trackClass="mt-1 h-1 bg-muted" />
    </div>
  );
}

export const Fact = (p: { label: ReactNode; children: ReactNode; mono?: boolean; className?: string }) => (
  <div className={cx("min-w-0", p.className)}>
    <div className="text-micro text-faint-foreground">{p.label}</div>
    <div className={cx("truncate text-caption text-foreground", p.mono && "font-mono")}>{p.children}</div>
  </div>
);

export const SectionLabel = (p: { children: ReactNode; trailing?: ReactNode }) => (
  <div className={cx("flex items-center gap-2", CAPS_LABEL)}>
    {p.children}
    {p.trailing && <span className="ml-auto normal-case tracking-normal">{p.trailing}</span>}
  </div>
);

export function doingNow(
  agent: FleetAgent,
  locale: Locale = "en",
): { label: string; tool: boolean; job: boolean; at: number | null } {
  const { activity } = agent;
  const tool = currentToolText(activity);
  if (tool) return { label: tool, tool: true, job: false, at: activity.last_event_at_ms };
  const jobs = onOwnJob(agent) ? jobsText(activity.jobs) : null;
  if (jobs) {
    return {
      label: locale === "zh" ? `后台任务：${jobs}` : `background job: ${jobs}`,
      tool: false,
      job: true,
      at: activity.last_event_at_ms,
    };
  }
  return { label: activity.last_event_name ?? "—", tool: false, job: false, at: activity.last_event_at_ms };
}

export const DoingIcon = (p: { now: { tool: boolean; job: boolean }; size?: number }) =>
  p.now.tool ? (
    <Wrench size={p.size ?? 12} className="shrink-0 text-success" />
  ) : p.now.job ? (
    <Hourglass size={p.size ?? 12} className="shrink-0 text-success" />
  ) : null;

export function PrincipalBadge({ principal }: { principal: string }) {
  const { locale } = useLocale();
  const cls =
    principal === "human"
      ? "bg-wait-tint text-warning ring-warning/30"
      : principal === "spawn_supervisor"
        ? "bg-foreground/[0.07] text-foreground ring-border-strong"
        : "bg-muted text-muted-foreground ring-surface-border";
  return (
    <span title={principal} className={cx(PILL, cls)}>
      {principalWords(principal, locale)}
    </span>
  );
}

export function CopyIds({ agentId, sessionId }: { agentId: string; sessionId: string }) {
  const { t } = useLocale();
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
            ? t(`复制失败，请手动选择：${ids}`, `Could not copy; select them: ${ids}`)
            : t(`复制 ID：${ids}`, `Copy the ids: ${ids}`)
        }
        aria-label={t("复制 Agent 与会话 ID", "Copy the agent and session ids")}
        className={cx(
          "inline-flex h-6 shrink-0 items-center gap-1 rounded-chip px-1 text-micro pointer-coarse:h-9 pointer-coarse:px-2",
          "text-faint-foreground hover:bg-surface-hover hover:text-foreground",
          FOCUS_RING,
        )}
      >
        {copied === "copied" ? (
          <Check size={11} aria-hidden="true" />
        ) : (
          <Copy size={11} aria-hidden="true" />
        )}
        {copied === "copied" && <span>{t("已复制", "Copied")}</span>}
        {copied === "failed" && (
          <span className="text-destructive">{t("未复制", "Not copied")}</span>
        )}
      </button>
    </span>
  );
}
