/* An objective mission's backlog on the Missions page (`/api/objectives`,
 * what the RSI page showed): how many objectives are settled, then each
 * one; a row opens to its prompt and, for a measured objective, the
 * ratchet of its landed values. */

import { ArrowRight, ChevronRight, ListChecks } from "lucide-react";
import { useState } from "react";

import { useStorePoll } from "../../storePoll";
import { relativeTime } from "../../format";
import type { RsiMission, RsiObjective } from "../../rsi";
import { fetchWholePrompt, focusObjective, metricPoints, promptTitle, solvedOnBaseNote } from "../../rsi";
import { MetricChart } from "../rsi/MetricChart";
import { formatMetric } from "../rsi/Phase";
import { AdtContractCard, FOCUS_RING, cx, tr, useLocale, type Locale } from "../ui";

const STATUS: Record<RsiObjective["status"], { zh: string; en: string; tone: string }> = {
  open: { zh: "进行中", en: "open", tone: "bg-info-tint text-info ring-info/25" },
  solved: { zh: "已解决", en: "solved", tone: "bg-ok-tint text-success ring-success/25" },
  met: { zh: "已达标", en: "met", tone: "bg-ok-tint text-success ring-success/25" },
  // Judged by the owner outside the gate; the fleet never assigns it.
  owner: { zh: "人工审阅", en: "Manual review", tone: "bg-wait-tint text-warning ring-warning/25" },
};

/** The words for an objective's status (`owner` reads as a manual review). */
export function objectiveStatusText(status: RsiObjective["status"], locale: Locale): string {
  return locale === "zh" ? STATUS[status].zh : STATUS[status].en;
}

function settled(objective: RsiObjective): boolean {
  return objective.status === "solved" || objective.status === "met";
}

export function ObjectivesPanel({ mission }: { mission: RsiMission }) {
  const { locale } = useLocale();
  const [openRow, setOpenRow] = useState<number | null>(null);
  const total = mission.objectives.length;
  const done = mission.objectives.filter(settled).length;
  const focus = focusObjective(mission);
  if (total === 0 && !mission.backlog_error) return null;
  return (
    <details className="group/objectives rounded-card bg-surface shadow-card">
      <summary
        className={cx(
          "flex cursor-pointer list-none flex-wrap items-center gap-x-3 gap-y-1 rounded-card px-3 py-2 [&::-webkit-details-marker]:hidden",
          FOCUS_RING,
        )}
      >
        <ChevronRight
          size={13}
          aria-hidden="true"
          className="shrink-0 text-faint-foreground transition-transform group-open/objectives:rotate-90"
        />
        <ListChecks size={14} aria-hidden="true" className="shrink-0 text-muted-foreground" />
        <span className="text-label font-semibold text-foreground">{tr(locale, "目标与指标", "Objectives & metrics")}</span>
        {total > 0 && (
          <span className="flex items-center gap-2">
            <span aria-hidden="true" className="h-1.5 w-20 overflow-hidden rounded-full bg-foreground/[0.08]">
              <span className="block h-full rounded-full bg-success" style={{ width: `${(done / total) * 100}%` }} />
            </span>
            <span className="tnum text-caption text-muted-foreground">
              {tr(locale, `${done}/${total} 已完成`, `${done}/${total} settled`)}
            </span>
          </span>
        )}
        {focus && !settled(focus) && (
          <span className="min-w-0 flex-1 truncate text-caption text-muted-foreground" title={focus.title}>
            {tr(locale, `当前：#${focus.id} ${focus.title}`, `Now: #${focus.id} ${focus.title}`)}
          </span>
        )}
      </summary>
      {mission.backlog_error && (
        <p className="border-t border-surface-border px-3 py-2 text-caption text-destructive">
          {tr(locale, `无法读取 backlog：${mission.backlog_error}`, `Could not read the backlog: ${mission.backlog_error}`)}
        </p>
      )}
      {total > 0 && (
        <ul className="divide-y divide-surface-border border-t border-surface-border">
          {mission.objectives.map((objective) => (
            <ObjectiveRow
              key={objective.id}
              mission={mission.id}
              objective={objective}
              open={openRow === objective.id}
              onToggle={() => setOpenRow((current) => (current === objective.id ? null : objective.id))}
            />
          ))}
        </ul>
      )}
    </details>
  );
}

function ObjectiveRow({
  mission,
  objective,
  open,
  onToggle,
}: {
  mission: number;
  objective: RsiObjective;
  open: boolean;
  onToggle: () => void;
}) {
  const { locale } = useLocale();
  const status = STATUS[objective.status];
  return (
    <li>
      <button
        type="button"
        onClick={onToggle}
        aria-expanded={open}
        title={promptTitle(objective)}
        className={cx(
          "flex w-full min-w-0 items-center gap-2 px-3 py-1.5 text-left hover:bg-surface-hover",
          open && "bg-surface-selected",
          FOCUS_RING,
        )}
      >
        <ChevronRight
          size={12}
          aria-hidden="true"
          className={cx("shrink-0 text-faint-foreground transition-transform", open && "rotate-90")}
        />
        <span className="tnum w-7 shrink-0 font-mono text-caption text-faint-foreground">{objective.id}</span>
        <span className="min-w-0 flex-1 truncate text-label text-foreground/90">{objective.title}</span>
        {objective.metric && objective.current !== null && (
          <span className="tnum shrink-0 font-mono text-caption text-muted-foreground">
            {formatMetric(objective.current, objective.unit)}
          </span>
        )}
        <span
          className={cx(
            "inline-flex h-5 shrink-0 items-center rounded-md px-1.5 text-micro font-medium ring-1 ring-inset",
            status.tone,
          )}
        >
          {objectiveStatusText(objective.status, locale)}
        </span>
      </button>
      {open && <ObjectiveDetail mission={mission} objective={objective} />}
    </li>
  );
}

/** An opened objective: its whole prompt, how it was settled, its tasks,
 * and the chart of its landed values when it is measured. */
function ObjectiveDetail({ mission, objective }: { mission: number; objective: RsiObjective }) {
  const { locale } = useLocale();
  const whole = useStorePoll(
    `objective-${mission}-${objective.id}`,
    (signal) => fetchWholePrompt(mission, objective.id, signal),
    600_000,
  );
  const prompt = whole.data?.prompt || objective.prompt;
  const points = metricPoints(objective);
  const latest = objective.landings[objective.landings.length - 1] ?? null;
  const solved = solvedOnBaseNote(objective);
  return (
    <div className="space-y-2.5 bg-page-canvas/50 px-3 pt-1 pb-3 pl-[3.25rem]">
      {prompt && (
        <p className="max-h-40 overflow-y-auto whitespace-pre-wrap break-words text-caption text-muted-foreground">
          {prompt}
        </p>
      )}
      <div className="flex flex-wrap items-center gap-x-3 gap-y-1 text-micro text-faint-foreground">
        {objective.tasks.length > 0 && (
          <span className="tnum">
            {tr(locale, "任务", "Tasks")}{" "}
            <span className="font-mono text-muted-foreground">{objective.tasks.map((task) => `T${task}`).join(" ")}</span>
          </span>
        )}
        {objective.target !== null && (
          <span className="tnum">
            {tr(locale, "目标值", "Target")} {formatMetric(objective.target, objective.unit)}
          </span>
        )}
        {objective.recurring && <span>{tr(locale, "周期性目标", "Recurring")}</span>}
        {solved && <span title={`objective.solved #${objective.solved_on_base?.event ?? ""}`}>{solved}</span>}
      </div>
      <AdtContractCard contract={objective.adt_contract} />
      {objective.metric && points.length > 0 && (
        <div className="rounded-md bg-surface px-1 pt-2 shadow-hairline">
          <div className="px-2 text-micro font-medium text-muted-foreground">{objective.metric}</div>
          <MetricChart
            points={points}
            unit={objective.unit}
            direction={objective.direction}
            target={objective.target}
            height={168}
          />
          {latest && (latest.baseline !== null || latest.candidate !== null) && (
            <div className="flex items-center gap-2 border-t border-surface-border px-2 py-1.5 text-micro text-muted-foreground">
              <span>{tr(locale, `最近合入 T${latest.task}`, `Last landing T${latest.task}`)}</span>
              <span className="tnum font-mono">{formatMetric(latest.baseline, objective.unit)}</span>
              <ArrowRight size={10} aria-hidden="true" className="text-faint-foreground" />
              <span className="tnum font-mono text-success">{formatMetric(latest.candidate, objective.unit)}</span>
              <span className="ml-auto">{relativeTime(latest.at_ms, locale)}</span>
            </div>
          )}
        </div>
      )}
    </div>
  );
}
