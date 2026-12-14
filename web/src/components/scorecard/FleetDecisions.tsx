import { ChevronRight, Scale } from "lucide-react";
import type { ReactNode } from "react";

import type { LadderStep } from "../../fleet";
import type { DecisionWindow, MissionIdle } from "../../fleetDecisions";
import { formatDuration } from "../../format";
import type { Locale } from "../../i18n";
import { cx, tr, useLocale } from "../ui";

interface LegendEntry {
  label: { zh: string; en: string };
  bar: string;
  hint: { zh: string; en: string };
}

const LADDER: Array<LegendEntry & { step: LadderStep }> = [
  {
    step: "rules",
    label: { zh: "规则", en: "Rules" },
    bar: "bg-muted-foreground",
    hint: { zh: "由确定性规则裁定", en: "Settled by deterministic rules" },
  },
  {
    step: "model",
    label: { zh: "Jev", en: "Jev" },
    bar: "bg-jev",
    hint: { zh: "模糊情形由模型裁判 Jev 裁定", en: "Ambiguous cases settled by the model judge" },
  },
  {
    step: "dispatcher",
    label: { zh: "调度器", en: "Dispatcher" },
    bar: "bg-info",
    hint: { zh: "调度器处理的常规情形", en: "Routine cases the dispatcher handled" },
  },
  {
    step: "supervisor",
    label: { zh: "主管", en: "Supervisor" },
    bar: "bg-chart-line",
    hint: { zh: "升级给主管 Agent 的决策", en: "Decisions escalated to the supervisor agent" },
  },
  {
    step: "human",
    label: { zh: "人工", en: "Human" },
    bar: "bg-warning",
    hint: { zh: "需要人介入的决策", en: "Decisions that needed a person" },
  },
];

const LIVENESS: LegendEntry = {
  label: { zh: "存活重启", en: "Liveness" },
  bar: "bg-faint-foreground",
  hint: {
    zh: "存活检查自动重启的引擎",
    en: "Engines restarted automatically by the liveness check",
  },
};

const KIND_LABELS: Record<string, { zh: string; en: string }> = {
  command: { zh: "命令", en: "commands" },
  pause: { zh: "暂停", en: "pauses" },
  resume: { zh: "恢复", en: "resumes" },
  owner_task: { zh: "指派任务", en: "owner tasks" },
  cancel_reassign: { zh: "取消并改派", en: "cancel & reassign" },
};

const WINDOW_ZH: Record<string, string> = {
  "last hour": "近 1 小时",
  "24 h": "24 小时",
  "7 d": "7 天",
  "30 d": "30 天",
  "90 d": "90 天",
};
const windowText = (locale: Locale, w: string) => tr(locale, WINDOW_ZH[w] ?? w, w);

function Cell({
  label,
  trailing,
  children,
  className,
}: {
  label: ReactNode;
  trailing?: ReactNode;
  children: ReactNode;
  className?: string;
}) {
  return (
    <div className={cx("min-w-0 rounded-card bg-surface px-4 py-3 shadow-card", className)}>
      <div className="mb-1.5 flex min-w-0 items-center gap-2 text-micro font-medium uppercase tracking-[0.08em] text-faint-foreground">
        <span className="min-w-0 truncate">{label}</span>
        {trailing && (
          <span className="ml-auto shrink-0 normal-case tracking-normal">{trailing}</span>
        )}
      </div>
      {children}
    </div>
  );
}

function Stat({
  label,
  value,
  tone,
  title,
}: {
  label: string;
  value: ReactNode;
  tone?: string;
  title?: string;
}) {
  return (
    <span className="inline-flex items-baseline gap-1" title={title}>
      <span className={cx("tnum font-medium text-foreground", tone)}>{value}</span>
      <span className="text-faint-foreground">{label}</span>
    </span>
  );
}

function formatRate(v: number | null): string {
  if (v == null) return "—";
  if (v === 0) return "0";
  return v < 0.01 ? v.toFixed(3) : v < 10 ? v.toFixed(2) : v.toFixed(1);
}

export function FleetDecisions({
  decisions,
  mission,
}: {
  decisions: DecisionWindow | null;
  mission: number | null;
}) {
  const { locale } = useLocale();
  return (
    <section
      aria-label={tr(locale, "决策分布", "How the fleet decides")}
      className="flex flex-col gap-2"
    >
      <h2 className="flex items-center gap-2 px-1 text-label font-medium text-foreground">
        <Scale size={14} className="text-muted-foreground" />
        {tr(locale, "决策分布", "How the fleet decides")}
      </h2>
      {decisions === null ? (
        <p className="px-1 text-caption text-faint-foreground">
          {tr(locale, "正在读取舰队决策…", "Reading the fleet's judgements…")}
        </p>
      ) : mission === null ? (
        <>
          <div
            className={cx(
              "grid grid-cols-1 gap-3",
              decisions.idleHoursByMission !== undefined &&
                "lg:grid-cols-[minmax(0,1.4fr)_minmax(0,1fr)]",
            )}
          >
            <Ladder decisions={decisions} />
            <Idle decisions={decisions} mission={null} />
          </div>
          <Judgements decisions={decisions} />
        </>
      ) : (
        <>
          <p className="px-1 text-caption text-faint-foreground">
            {tr(
              locale,
              "决策阶梯与判定只统计全舰队；选择“全部作用域”查看。",
              "The ladder and judgements are fleet-wide; pick “All scopes” to see them.",
            )}
          </p>
          <Idle decisions={decisions} mission={mission} />
        </>
      )}
    </section>
  );
}

function Ladder({ decisions }: { decisions: DecisionWindow }) {
  const { locale } = useLocale();
  const l = decisions.ladder;
  const kinds = Object.entries(decisions.interventionsByKind ?? {}).filter(
    ([, count]) => count > 0,
  );
  const bar = [
    ...LADDER.map((e) => ({ ...e, count: l.counts[e.step] })),
    { ...LIVENESS, step: "liveness", count: l.counts.liveness },
  ];
  return (
    <Cell
      label={`${tr(locale, "决策阶梯", "Decision ladder")} · ${windowText(locale, l.window)}`}
      trailing={
        l.failuresPerHour !== null && (
          <Stat
            label={tr(locale, "失败/小时", "failures/h")}
            value={l.failuresPerHour}
            tone={l.failuresPerHour > 0 ? "text-destructive" : undefined}
          />
        )
      }
    >
      <div
        className="flex flex-wrap items-baseline gap-x-2 gap-y-0.5"
        title={tr(
          locale,
          "每 Agent 小时的人工介入：窗口内每次人工介入（命令、暂停、恢复、指派任务、取消并改派）÷ Agent 运行小时数；0 表示全程无人介入。",
          "Human per agent-hour: each time a person stepped in (a command, a pause, a resume, a " +
            "task they assigned, a cancel and reassign), divided by the hours agents ran; 0 means " +
            "the fleet ran without anyone.",
        )}
      >
        <span
          className={cx(
            "tnum text-title-sm leading-none font-semibold",
            l.humanPerAgentHour == null
              ? "text-faint-foreground"
              : l.humanPerAgentHour === 0
                ? "text-success"
                : "text-warning",
          )}
        >
          {formatRate(l.humanPerAgentHour)}
        </span>
        <span className="cursor-help whitespace-nowrap text-caption text-muted-foreground underline decoration-dotted underline-offset-2">
          {tr(locale, "人工 / Agent 小时", "human per agent-hour")}
        </span>
        <span className="tnum ml-auto whitespace-nowrap text-caption text-faint-foreground">
          {l.agentHours == null ? "—" : l.agentHours.toFixed(1)}{" "}
          {tr(locale, "Agent 小时", "agent-h")}
        </span>
      </div>
      <div className="mt-2 flex h-1.5 gap-px overflow-hidden rounded-full bg-muted">
        {l.total > 0 &&
          bar.map((e) =>
            e.count <= 0 ? null : (
              <div
                key={e.step}
                title={`${tr(locale, e.label.zh, e.label.en)}: ${e.count}`}
                className={cx("h-full min-w-[3px]", e.bar)}
                style={{ flexGrow: e.count, flexBasis: 0 }}
              />
            ),
          )}
      </div>
      <ol className="mt-2 flex flex-wrap items-center gap-x-1 gap-y-1 text-caption">
        {LADDER.map((e, i) => {
          const count = l.counts[e.step],
            isHuman = e.step === "human";
          return (
            <li
              key={e.step}
              className="inline-flex items-center gap-1"
              title={tr(locale, e.hint.zh, e.hint.en)}
            >
              {i > 0 && (
                <ChevronRight
                  size={12}
                  aria-hidden="true"
                  className="shrink-0 text-faint-foreground"
                />
              )}
              <span className={cx("size-1.5 shrink-0 rounded-full", e.bar)} />
              <span className={cx("text-muted-foreground", isHuman && count > 0 && "text-warning")}>
                {tr(locale, e.label.zh, e.label.en)}
              </span>
              <span
                className={cx(
                  "tnum font-medium",
                  count === 0
                    ? "text-faint-foreground"
                    : isHuman
                      ? "text-warning"
                      : "text-foreground",
                )}
              >
                {count}
              </span>
            </li>
          );
        })}
        <li
          data-ladder-liveness
          className="ml-2 inline-flex items-center gap-1 border-l border-surface-border pl-2"
          title={tr(locale, LIVENESS.hint.zh, LIVENESS.hint.en)}
        >
          <span className={cx("size-1.5 shrink-0 rounded-full", LIVENESS.bar)} />
          <span className="text-muted-foreground">
            {tr(locale, LIVENESS.label.zh, LIVENESS.label.en)}
          </span>
          <span
            className={cx(
              "tnum font-medium",
              l.counts.liveness === 0 ? "text-faint-foreground" : "text-foreground",
            )}
          >
            {l.counts.liveness}
          </span>
        </li>
      </ol>
      {(kinds.length > 0 || l.extra.length > 0) && (
        <div className="mt-1.5 flex flex-wrap gap-x-3 gap-y-0.5 text-micro text-faint-foreground">
          {kinds.length > 0 && (
            <span title={tr(locale, "窗口内人工介入按类型", "The window's interventions by kind")}>
              {tr(locale, "人工介入：", "Interventions: ")}
              {kinds.map(([k, count], i) => (
                <span key={k}>
                  {i > 0 && " · "}
                  <span className="tnum text-muted-foreground">{count}</span>{" "}
                  {KIND_LABELS[k] ? tr(locale, KIND_LABELS[k].zh, KIND_LABELS[k].en) : k}
                </span>
              ))}
            </span>
          )}
          {l.extra.map(([name, count]) => (
            <span key={name}>
              <span className="tnum text-muted-foreground">{count}</span> {name}
            </span>
          ))}
        </div>
      )}
    </Cell>
  );
}

function Judgements({ decisions }: { decisions: DecisionWindow }) {
  const { locale } = useLocale();
  const j = decisions.judgements;
  const share = j.jevShare == null ? "—" : `${Math.round(j.jevShare * 100)}%`;
  return (
    <details data-judgements className="group min-w-0 rounded-card bg-surface shadow-card">
      <summary className="flex min-w-0 cursor-pointer list-none items-center gap-2 px-4 py-2.5 text-caption select-none [&::-webkit-details-marker]:hidden">
        <ChevronRight
          size={12}
          aria-hidden="true"
          className="shrink-0 text-faint-foreground transition-transform group-open:rotate-90"
        />
        <span className="shrink-0 text-micro font-medium uppercase tracking-[0.08em] text-faint-foreground">
          {tr(locale, "判定", "Judgements")} · {windowText(locale, j.window)}
        </span>
        <span className="tnum ml-auto flex min-w-0 flex-wrap justify-end gap-x-3">
          <Stat label={tr(locale, "次", "total")} value={j.total} />
          <Stat label={tr(locale, "Jev 占比", "Jev share")} value={share} tone="text-jev" />
          {j.unavailable > 0 && (
            <Stat
              label={tr(locale, "Jev 不可达", "Jev unreachable")}
              value={j.unavailable}
              tone="text-warning"
            />
          )}
        </span>
      </summary>
      <div className="border-t border-surface-border px-4 py-3">
        <div
          className="flex h-1.5 overflow-hidden rounded-full bg-muted"
          title={`rules ${j.rules} · Jev ${j.jev}${j.other ? ` · other ${j.other}` : ""}`}
        >
          {j.total > 0 && (
            <>
              <div
                className="h-full bg-muted-foreground/70"
                style={{ width: `${(j.rules / j.total) * 100}%` }}
              />
              <div className="h-full bg-jev" style={{ width: `${(j.jev / j.total) * 100}%` }} />
              <div
                className="h-full bg-faint-foreground/50"
                style={{ width: `${(j.other / j.total) * 100}%` }}
              />
            </>
          )}
        </div>
        <div className="mt-1.5 flex flex-wrap gap-x-3 gap-y-0.5 text-caption">
          <Stat label={tr(locale, "规则", "rules")} value={j.rules} />
          <Stat label="Jev" value={j.jev} tone="text-jev" />
          <Stat label="Jev p50" value={j.jevP50Ms == null ? "—" : formatDuration(j.jevP50Ms)} />
          <Stat
            label={tr(locale, "Jev 不可达", "Jev unreachable")}
            value={j.unavailable}
            tone={j.unavailable > 0 ? "text-warning" : undefined}
            title={tr(
              locale,
              "Jev 不可达、沿用规则判断的次数",
              "Judgements where Jev could not be reached and the rules' guess stood",
            )}
          />
          <Stat
            label={tr(locale, "意见不一", "disagreed")}
            value={j.disagreed}
            title={tr(
              locale,
              "Jev 最终判断与规则不同的次数",
              "Jev's final state differed from the rules' guess",
            )}
          />
        </div>
      </div>
    </details>
  );
}

function Idle({ decisions, mission }: { decisions: DecisionWindow; mission: number | null }) {
  const { locale } = useLocale();
  if (decisions.idleHoursByMission === undefined) return null;
  const rows = decisions.idleHoursByMission.filter(
    (r) => mission === null || r.mission === mission,
  );
  return (
    <Cell
      label={`${tr(locale, "各任务空闲小时", "Idle hours by mission")} · ${windowText(locale, decisions.ladder.window)}`}
    >
      {rows.length === 0 ? (
        <div className="text-caption text-faint-foreground">
          {tr(locale, "没有开放中的任务。", "No mission was open.")}
        </div>
      ) : (
        <ul className="flex flex-col gap-1 text-caption">
          {rows.map((r) => (
            <IdleRow key={r.mission} mission={r} />
          ))}
        </ul>
      )}
    </Cell>
  );
}

function IdleRow({ mission }: { mission: MissionIdle }) {
  const { locale } = useLocale();
  const share = mission.hours > 0 ? mission.idleHours / mission.hours : 0;
  return (
    <li
      className="flex min-w-0 items-baseline gap-2"
      title={tr(
        locale,
        `${mission.hours} 小时中 ${mission.idleHours} 小时无任务在途`,
        `${mission.idleHours} of ${mission.hours} h with no task in flight`,
      )}
    >
      <span className="tnum shrink-0 text-faint-foreground">#{mission.mission}</span>
      <span className="min-w-0 flex-1 truncate text-muted-foreground">{mission.text}</span>
      <span className={cx("tnum shrink-0", mission.idle ? "text-warning" : "text-foreground")}>
        {mission.idleHours.toFixed(0)} / {mission.hours.toFixed(0)} h
      </span>
      <span className="tnum w-9 shrink-0 text-right text-faint-foreground">
        {Math.round(share * 100)}%
      </span>
      {mission.idle && (
        <span className="shrink-0 rounded-full bg-warning/10 px-1.5 text-micro font-medium text-warning">
          {tr(locale, "空闲", "idle")}
        </span>
      )}
      {mission.pausedHours > 0 && (
        <span
          className="tnum shrink-0 rounded-full bg-muted px-1.5 text-micro font-medium text-muted-foreground"
          title={tr(
            locale,
            "所有者已暂停：暂停时间不算空闲",
            "The owner paused it: paused hours are not idle",
          )}
        >
          {tr(
            locale,
            `暂停 ${mission.pausedHours.toFixed(0)} h`,
            `paused ${mission.pausedHours.toFixed(0)} h`,
          )}
        </span>
      )}
      {mission.ownerWork && (
        <span
          className="shrink-0 rounded-full bg-muted px-1.5 text-micro font-medium text-muted-foreground"
          title={tr(
            locale,
            "没有目标积压：工作来自所有者，此处空闲不算损失",
            "No objective backlog: its work comes from the owner, so idle hours here are no loss",
          )}
        >
          {tr(locale, "所有者工作", "owner work")}
        </span>
      )}
    </li>
  );
}
