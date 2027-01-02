import { Eye, GitBranch, Terminal, Wrench } from "lucide-react";
import type { ReactNode } from "react";

import type { Execution, Observation, RsiSummary, SessionDetail } from "../api";
import { executionFields, executionLine } from "../executionFacts";
import { relativeTime } from "../format";
import { stateLabelUpper, type FleetState } from "../fleet";
import { localizeHaltReason } from "../ordering";
import { Card, CardHeader, INSET_BOX, ProgressBar, cx, taskStateLabel, useLocale, verdictLabel } from "./ui";

interface DetailsRailProps {
  rsi: RsiSummary | null;
  detail: SessionDetail | null;
  observation: Observation | null;
  className?: string;
}

export function latestExecution(detail: SessionDetail | null): Execution | null {
  if (!detail) return null;
  return [...detail.executions].sort((a, b) => b.started_at_ms - a.started_at_ms)[0] ?? null;
}

export function ExecutionSummary(p: { detail: SessionDetail | null; className?: string }) {
  const { locale, t } = useLocale();
  const execution = latestExecution(p.detail);
  if (!execution) return null;
  const running = execution.ended_at_ms === null;
  const parts = executionLine(execution, Date.now(), locale);
  return (
    <span
      className={cx("tnum items-center gap-1.5 text-caption text-muted-foreground", p.className ?? "inline-flex")}
      title={`${execution.execution_id} · ${t("开始于", "started")} ${relativeTime(execution.started_at_ms, locale)}`}
    >
      <Terminal size={12} aria-hidden="true" className="shrink-0 text-faint-foreground" />
      {parts.map((part, i) => (
        <span key={i} className="inline-flex items-center gap-1.5">
          {i > 0 && <span className="text-faint-foreground">·</span>}
          <span className={running && i === 1 ? "text-success" : undefined}>{part}</span>
        </span>
      ))}
    </span>
  );
}

export function DetailsRail({ rsi, detail, observation, className }: DetailsRailProps) {
  const { t } = useLocale();
  return (
    <aside
      aria-label={t("会话详情", "Session details")}
      className={cx(
        "flex w-80 shrink-0 flex-col gap-3 overflow-y-auto border-l border-surface-border bg-app-shell p-3 lg:w-72 xl:w-80",
        className,
      )}
    >
      <RailContent rsi={rsi} detail={detail} observation={observation} />
    </aside>
  );
}

const RowField = ({ label, value, wrap = false }: { label: string; value: ReactNode; wrap?: boolean }) => (
  <div className="flex items-baseline justify-between gap-3">
    <span className="shrink-0 text-label text-muted-foreground">{label}</span>
    <span
      title={typeof value === "string" || typeof value === "number" ? String(value) : undefined}
      className={cx("min-w-0 text-right text-label text-foreground", wrap ? "text-pretty" : "truncate")}
    >
      {value}
    </span>
  </div>
);

export function RailContent(p: Omit<DetailsRailProps, "className"> & { withExecution?: boolean }) {
  const { rsi, detail, observation, withExecution = false } = p;
  const { locale, t } = useLocale();
  const tools = detail?.open_tools ?? [];
  const execution = withExecution ? latestExecution(detail) : null;
  const residentRsi =
    rsi && detail && rsi.resident_session !== null && rsi.resident_session === detail.session_id
      ? rsi
      : null;

  return (
    <>
      <Card>
        <CardHeader
          icon={<Eye size={14} />}
          title={t("判断", "Judgement")}
          meta={
            observation && (
              <span className="font-mono text-micro text-faint-foreground">
                {observation.judge}
              </span>
            )
          }
        />
        <div className="space-y-2 p-4">
          {observation ? (
            <>
              <RowField
                label={t("状态", "State")}
                value={
                  <span className="font-medium">
                    {stateLabelUpper(observation.state.toUpperCase() as FleetState, locale)}
                  </span>
                }
              />
              <div>
                <div className="flex items-baseline justify-between gap-3">
                  <span className="text-label text-muted-foreground">{t("置信度", "Confidence")}</span>
                  <span className="tnum text-label text-foreground">
                    {Math.round(observation.confidence * 100)}%
                  </span>
                </div>
                <ProgressBar
                  pct={observation.confidence * 100}
                  trackClass="mt-1.5 h-1 bg-foreground/[0.07]"
                  fillClass="bg-chart-line/70"
                />
              </div>
              {observation.reason && (
                <p
                  className="rounded-md bg-muted px-2.5 py-2 text-caption text-foreground/80"
                  title={`seq ${observation.based_on_seq}`}
                >
                  {observation.reason}
                </p>
              )}
            </>
          ) : (
            <p className="py-1 text-caption text-faint-foreground">{t("尚无判断", "Not judged yet")}</p>
          )}
        </div>
      </Card>

      {withExecution && execution && (
        <Card>
          <CardHeader icon={<Terminal size={14} />} title={t("执行", "Execution")} />
          <div className="space-y-2 p-4">
            {executionFields(execution, Date.now(), locale).map(([label, value], i) => (
              <RowField
                key={label}
                label={label}
                value={i === 0 ? <span className="font-mono">{value}</span> : value}
              />
            ))}
          </div>
        </Card>
      )}

      {tools.length > 0 && (
        <Card>
          <CardHeader
            icon={<Wrench size={14} />}
            title={t("进行中的工具", "Open tools")}
            meta={<span className="tnum">{tools.length}</span>}
          />
          <div className="space-y-1.5 p-3">
            {tools.map((tool) => (
              <div
                key={`${tool.tool_use_id}-${tool.session_seq}`}
                className={cx(INSET_BOX, "flex items-center gap-2 rounded-md")}
                title={tool.tool_use_id}
              >
                <span className="size-1.5 animate-spawn-pulse rounded-full bg-warning" />
                <span className="min-w-0 truncate text-label font-medium text-foreground">
                  {tool.tool_name}
                </span>
                <span className="tnum ml-auto shrink-0 font-mono text-micro text-faint-foreground">
                  #{tool.session_seq}
                </span>
              </div>
            ))}
          </div>
        </Card>
      )}

      {residentRsi && (
        <Card>
          <CardHeader
            icon={<GitBranch size={14} />}
            title={t(`自研迭代 · 任务 #${residentRsi.mission}`, `Self-iteration · mission #${residentRsi.mission}`)}
          />
          <div className="space-y-2 p-4">
            <RowField
              label={t("基线", "Baseline")}
              value={
                <span className="font-mono">
                  {residentRsi.baseline ? residentRsi.baseline.slice(0, 8) : "—"}
                </span>
              }
            />
            {residentRsi.halted && (
              <RowField label={t("已暂停", "Halted")} value={localizeHaltReason(residentRsi.halted, locale)} />
            )}
            <RowField
              label={t("当前任务", "Task")}
              value={
                residentRsi.open_task
                  ? `#${residentRsi.open_task.id} · ${taskStateLabel(residentRsi.open_task.state, locale)}`
                  : "—"
              }
            />
            {residentRsi.open_task?.last_verdict && (
              <RowField
                label={t("最近结论", "Last verdict")}
                value={verdictLabel(residentRsi.open_task.last_verdict, locale)}
              />
            )}
            <RowField
              label={t("目标", "Objectives")}
              wrap
              value={t(
                `${residentRsi.objectives.open} 进行中 · ${residentRsi.objectives.met} 达成`,
                `${residentRsi.objectives.open} open · ${residentRsi.objectives.met} met`,
              )}
            />
          </div>
        </Card>
      )}
    </>
  );
}
