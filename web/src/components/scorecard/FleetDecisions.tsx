import { ChevronRight, Scale } from "lucide-react";
import type { ReactNode } from "react";

import type { LadderStep } from "../../fleet";
import type { DecisionWindow, MissionIdle } from "../../fleetDecisions";
import { formatDuration } from "../../format";
import { CAPS_LABEL, ToneChip, cx, useLocale } from "../ui";

const LADDER: ReadonlyArray<{
  step: LadderStep;
  label: [string, string];
  bar: string;
  hint: [string, string];
}> = [
  {
    step: "rules",
    label: ["规则", "Rules"],
    bar: "bg-muted-foreground",
    hint: ["由确定性规则裁定", "Settled by deterministic rules"],
  },
  {
    step: "model",
    label: ["模型裁判", "Model judge"],
    bar: "bg-jev",
    hint: ["模糊情形由模型裁判裁定", "Ambiguous cases settled by the model judge"],
  },
  {
    step: "dispatcher",
    label: ["调度器", "Dispatcher"],
    bar: "bg-info",
    hint: ["调度器处理的常规情形", "Routine cases the dispatcher handled"],
  },
  {
    step: "supervisor",
    label: ["主管", "Supervisor"],
    bar: "bg-chart-line",
    hint: ["升级给主管 Agent 的决策", "Decisions escalated to the supervisor agent"],
  },
  {
    step: "human",
    label: ["人工", "Human"],
    bar: "bg-warning",
    hint: ["需要人介入的决策", "Decisions that needed a person"],
  },
];

const LIVENESS = {
  label: ["存活重启", "Liveness"] as [string, string],
  bar: "bg-faint-foreground",
  hint: [
    "存活检查自动重启的引擎",
    "Engines restarted automatically by the liveness check",
  ] as [string, string],
};

const KIND_LABELS: Record<string, [string, string]> = {
  command: ["命令", "commands"],
  pause: ["暂停", "pauses"],
  resume: ["恢复", "resumes"],
  owner_task: ["指派任务", "owner tasks"],
  cancel_reassign: ["取消并改派", "cancel & reassign"],
};

const WINDOW_ZH: Record<string, string> = {
  "last hour": "近 1 小时",
  "24 h": "24 小时",
  "7 d": "7 天",
  "30 d": "30 天",
  "90 d": "90 天",
};

const formatRate = (v: number | null): string =>
  v == null ? "—" : v === 0 ? "0" : v < 0.01 ? v.toFixed(3) : v < 10 ? v.toFixed(2) : v.toFixed(1);

const Cell = (p: { label: ReactNode; trailing?: ReactNode; children: ReactNode; className?: string }) => (
  <div className={cx("min-w-0 rounded-card bg-surface px-4 py-3 shadow-card", p.className)}>
    <div className={cx("mb-1.5 flex min-w-0 items-center gap-2", CAPS_LABEL)}>
      <span className="min-w-0 truncate">{p.label}</span>
      {p.trailing && <span className="ml-auto shrink-0 normal-case tracking-normal">{p.trailing}</span>}
    </div>
    {p.children}
  </div>
);

const Stat = (p: { label: string; value: ReactNode; tone?: string; title?: string }) => (
  <span className="inline-flex items-baseline gap-1" title={p.title}>
    <span className={cx("tnum font-medium text-foreground", p.tone)}>{p.value}</span>
    <span className="text-faint-foreground">{p.label}</span>
  </span>
);

export function FleetDecisions(p: { decisions: DecisionWindow | null; mission: number | null }) {
  const { decisions, mission } = p;
  const { t } = useLocale();
  return (
    <section aria-label={t("决策分布", "How the fleet decides")} className="flex flex-col gap-2">
      <h2 className="flex items-center gap-2 px-1 text-label font-medium text-foreground">
        <Scale size={14} className="text-muted-foreground" />
        {t("决策分布", "How the fleet decides")}
      </h2>
      {decisions === null ? (
        <p className="px-1 text-caption text-faint-foreground">
          {t("正在读取舰队决策…", "Reading the fleet's judgements…")}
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
            {t(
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
  const { t } = useLocale();
  const l = decisions.ladder;
  const kinds = Object.entries(decisions.interventionsByKind ?? {}).filter(([, c]) => c > 0);
  const bar = [
    ...LADDER.map((e) => ({ ...e, count: l.counts[e.step] })),
    { ...LIVENESS, step: "liveness", count: l.counts.liveness },
  ];
  return (
    <Cell
      label={`${t("决策阶梯", "Decision ladder")} · ${t(Object.hasOwn(WINDOW_ZH, l.window) ? WINDOW_ZH[l.window] : l.window, l.window)}`}
      trailing={
        l.failuresPerHour !== null && (
          <Stat
            label={t("失败/小时", "failures/h")}
            value={l.failuresPerHour}
            tone={l.failuresPerHour > 0 ? "text-destructive" : undefined}
          />
        )
      }
    >
      <div
        className="flex flex-wrap items-baseline gap-x-2 gap-y-0.5"
        title={t(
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
          {t("人工 / Agent 小时", "human per agent-hour")}
        </span>
        <span className="tnum ml-auto whitespace-nowrap text-caption text-faint-foreground">
          {l.agentHours == null ? "—" : l.agentHours.toFixed(1)} {t("Agent 小时", "agent-h")}
        </span>
      </div>
      <div className="mt-2 flex h-1.5 gap-px overflow-hidden rounded-full bg-muted">
        {l.total > 0 &&
          bar.map((e) =>
            e.count <= 0 ? null : (
              <div
                key={e.step}
                title={`${t(...e.label)}: ${e.count}`}
                className={cx("h-full min-w-[3px]", e.bar)}
                style={{ flexGrow: e.count, flexBasis: 0 }}
              />
            ),
          )}
      </div>
      <ol className="mt-2 flex flex-wrap items-center gap-x-1 gap-y-1 text-caption">
        {LADDER.map((e, i) => {
          const count = l.counts[e.step];
          const isHuman = e.step === "human";
          return (
            <li key={e.step} className="inline-flex items-center gap-1" title={t(...e.hint)}>
              {i > 0 && (
                <ChevronRight
                  size={12}
                  aria-hidden="true"
                  className="shrink-0 text-faint-foreground"
                />
              )}
              <span className={cx("size-1.5 shrink-0 rounded-full", e.bar)} />
              <span className={cx("text-muted-foreground", isHuman && count > 0 && "text-warning")}>
                {t(...e.label)}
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
          title={t(...LIVENESS.hint)}
        >
          <span className={cx("size-1.5 shrink-0 rounded-full", LIVENESS.bar)} />
          <span className="text-muted-foreground">{t(...LIVENESS.label)}</span>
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
            <span title={t("窗口内人工介入按类型", "The window's interventions by kind")}>
              {t("人工介入：", "Interventions: ")}
              {kinds.map(([k, count], i) => (
                <span key={k}>
                  {i > 0 && " · "}
                  <span className="tnum text-muted-foreground">{count}</span>{" "}
                  {Object.hasOwn(KIND_LABELS, k) ? t(...KIND_LABELS[k]) : k}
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
  const { t } = useLocale();
  const j = decisions.judgements;
  const share = j.jevShare == null ? "—" : `${Math.round(j.jevShare * 100)}%`;
  const segs = [
    ["bg-muted-foreground/70", j.rules],
    ["bg-jev", j.jev],
    ["bg-faint-foreground/50", j.other],
  ] as const;
  return (
    <details data-judgements className="group min-w-0 rounded-card bg-surface shadow-card">
      <summary className="flex min-w-0 cursor-pointer list-none items-center gap-2 px-4 py-2.5 text-caption select-none [&::-webkit-details-marker]:hidden">
        <ChevronRight
          size={12}
          aria-hidden="true"
          className="shrink-0 text-faint-foreground transition-transform group-open:rotate-90"
        />
        <span className={cx("shrink-0", CAPS_LABEL)}>
          {t("判定", "Judgements")} · {t(Object.hasOwn(WINDOW_ZH, j.window) ? WINDOW_ZH[j.window] : j.window, j.window)}
        </span>
        <span className="tnum ml-auto flex min-w-0 flex-wrap justify-end gap-x-3">
          <Stat label={t("次", "total")} value={j.total} />
          <Stat label={t("模型裁判占比", "Model judge share")} value={share} tone="text-jev" />
          {j.unavailable > 0 && (
            <Stat
              label={t("模型裁判不可达", "Model judge unreachable")}
              value={j.unavailable}
              tone="text-warning"
            />
          )}
        </span>
      </summary>
      <div className="border-t border-surface-border px-4 py-3">
        <div
          className="flex h-1.5 overflow-hidden rounded-full bg-muted"
          title={t(
            `规则 ${j.rules} · 模型裁判 ${j.jev}${j.other ? ` · 其他 ${j.other}` : ""}`,
            `rules ${j.rules} · model judge ${j.jev}${j.other ? ` · other ${j.other}` : ""}`,
          )}
        >
          {j.total > 0 &&
            segs.map(([cls, n]) => (
              <div key={cls} className={cx("h-full", cls)} style={{ width: `${(n / j.total) * 100}%` }} />
            ))}
        </div>
        <div className="mt-1.5 flex flex-wrap gap-x-3 gap-y-0.5 text-caption">
          <Stat label={t("规则", "rules")} value={j.rules} />
          <Stat label={t("模型裁判", "Model judge")} value={j.jev} tone="text-jev" />
          <Stat label={t("模型裁判 p50", "Model judge p50")} value={j.jevP50Ms == null ? "—" : formatDuration(j.jevP50Ms)} />
          <Stat
            label={t("模型裁判不可达", "Model judge unreachable")}
            value={j.unavailable}
            tone={j.unavailable > 0 ? "text-warning" : undefined}
            title={t(
              "模型裁判不可达、沿用规则判断的次数",
              "Judgements where the model judge could not be reached and the rules' guess stood",
            )}
          />
          <Stat
            label={t("意见不一", "disagreed")}
            value={j.disagreed}
            title={t(
              "模型裁判最终判断与规则不同的次数",
              "Model judge's final state differed from the rules' guess",
            )}
          />
        </div>
      </div>
    </details>
  );
}

function Idle({ decisions, mission }: { decisions: DecisionWindow; mission: number | null }) {
  const { t } = useLocale();
  if (decisions.idleHoursByMission === undefined) return null;
  const rows = decisions.idleHoursByMission.filter((r) => mission === null || r.mission === mission);
  const w = decisions.ladder.window;
  return (
    <Cell label={`${t("各任务空闲小时", "Idle hours by mission")} · ${t(Object.hasOwn(WINDOW_ZH, w) ? WINDOW_ZH[w] : w, w)}`}>
      {rows.length === 0 ? (
        <div className="text-caption text-faint-foreground">
          {t("没有开放中的任务。", "No mission was open.")}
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
  const { t } = useLocale();
  const share = mission.hours > 0 ? mission.idleHours / mission.hours : 0;
  return (
    <li
      className="flex min-w-0 items-baseline gap-2"
      title={t(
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
        <ToneChip tone="warn" className="rounded-full">
          {t("空闲", "idle")}
        </ToneChip>
      )}
      {mission.pausedHours > 0 && (
        <ToneChip
          tone="idle"
          className="tnum rounded-full"
          title={t(
            "所有者已暂停：暂停时间不算空闲",
            "The owner paused it: paused hours are not idle",
          )}
        >
          {t(`暂停 ${mission.pausedHours.toFixed(0)} h`, `paused ${mission.pausedHours.toFixed(0)} h`)}
        </ToneChip>
      )}
      {mission.ownerWork && (
        <ToneChip
          tone="idle"
          className="rounded-full"
          title={t(
            "没有目标积压：工作来自所有者，此处空闲不算损失",
            "No objective backlog: its work comes from the owner, so idle hours here are no loss",
          )}
        >
          {t("所有者工作", "owner work")}
        </ToneChip>
      )}
    </li>
  );
}
