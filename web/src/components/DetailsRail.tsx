import { Eye, GitBranch, Terminal, Wrench } from "lucide-react";
import type { ReactNode } from "react";

import type { Execution, Observation, RsiSummary, SessionDetail } from "../api";
import { executionFields, executionLine } from "../executionFacts";
import { relativeTime } from "../format";
import { stateLabelUpper, type FleetState } from "../fleet";
import { stateWords } from "../ordering";
import { Card, CardHeader, cx, tr, useLocale } from "./ui";

interface DetailsRailProps {
  rsi: RsiSummary | null;
  detail: SessionDetail | null;
  observation: Observation | null;
  className?: string;
}

/** The session's latest execution, the one its header and drawer name. */
export function latestExecution(detail: SessionDetail | null): Execution | null {
  if (!detail) return null;
  return (
    [...detail.executions].sort((left, right) => right.started_at_ms - left.started_at_ms)[0] ??
    null
  );
}

/** The latest execution in one line, for the session's header
 * (design-ui-information.md §2.6: the Execution card collapsed into it):
 * "<engine> · running 12m" or "<engine> · exited 0 · 3m · stopped". The id and
 * the start are on hover here, and fields in the details panel. */
export function ExecutionSummary({
  detail,
  className,
}: {
  detail: SessionDetail | null;
  className?: string;
}) {
  const { locale } = useLocale();
  const execution = latestExecution(detail);
  if (!execution) return null;
  const running = execution.ended_at_ms === null;
  const parts = executionLine(execution, Date.now(), locale);
  return (
    <span
      className={cx("tnum inline-flex items-center gap-1.5 text-caption text-muted-foreground", className)}
      title={`${execution.execution_id} · ${tr(locale, "开始于", "started")} ${relativeTime(execution.started_at_ms, locale)}`}
    >
      <Terminal size={12} aria-hidden="true" className="shrink-0 text-faint-foreground" />
      {parts.map((part, index) => (
        <span key={index} className="inline-flex items-center gap-1.5">
          {index > 0 && <span className="text-faint-foreground">·</span>}
          <span className={running && index === 1 ? "text-success" : undefined}>{part}</span>
        </span>
      ))}
    </span>
  );
}

/** The Sessions view's details panel on wide screens: folded by default,
 * opened from the page header, and never beside an open span detail. */
export function DetailsRail({
  rsi,
  detail,
  observation,
  className,
}: DetailsRailProps) {
  const { locale } = useLocale();
  return (
    <aside
      aria-label={tr(locale, "会话详情", "Session details")}
      className={cx(
        "flex w-80 shrink-0 flex-col gap-3 overflow-y-auto border-l border-surface-border bg-app-shell p-3",
        className,
      )}
    >
      <RailContent rsi={rsi} detail={detail} observation={observation} />
    </aside>
  );
}

/** The rail's cards (design-ui-information.md §2.6: one useful card at a
 * time): the judgement always; the open tools only while some are open; the
 * RSI card only on the resident's own trace. The execution is in the
 * header (ExecutionSummary) on wide screens; `withExecution` puts it here
 * too, for the phone drawer, whose header has no room for it. */
export function RailContent({
  rsi,
  detail,
  observation,
  withExecution = false,
}: Omit<DetailsRailProps, "className"> & { withExecution?: boolean }) {
  const { locale } = useLocale();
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
          title={tr(locale, "判断", "Judgement")}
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
              <Field
                label={tr(locale, "状态", "State")}
                value={
                  <span className="font-medium">
                    {stateLabelUpper(observation.state.toUpperCase() as FleetState, locale)}
                  </span>
                }
              />
              <div>
                <div className="flex items-baseline justify-between gap-3">
                  <span className="text-label text-muted-foreground">
                    {tr(locale, "置信度", "Confidence")}
                  </span>
                  <span className="tnum text-label text-foreground">
                    {Math.round(observation.confidence * 100)}%
                  </span>
                </div>
                <div className="mt-1.5 h-1 overflow-hidden rounded-full bg-foreground/[0.07]">
                  <div
                    className="h-full rounded-full bg-chart-line/70"
                    style={{
                      width: `${Math.min(100, Math.max(0, observation.confidence * 100))}%`,
                    }}
                  />
                </div>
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
            <Empty text={tr(locale, "尚无判断", "Not judged yet")} />
          )}
        </div>
      </Card>

      {withExecution && execution && (
        <Card>
          <CardHeader icon={<Terminal size={14} />} title={tr(locale, "执行", "Execution")} />
          <div className="space-y-2 p-4">
            {executionFields(execution, Date.now(), locale).map(([label, value], index) => (
              <Field
                key={label}
                label={label}
                value={index === 0 ? <span className="font-mono">{value}</span> : value}
              />
            ))}
          </div>
        </Card>
      )}

      {tools.length > 0 && (
        <Card>
          <CardHeader
            icon={<Wrench size={14} />}
            title={tr(locale, "进行中的工具", "Open tools")}
            meta={<span className="tnum">{tools.length}</span>}
          />
          <div className="space-y-1.5 p-3">
            {tools.map((tool) => (
              <div
                key={`${tool.tool_use_id}-${tool.session_seq}`}
                className="flex items-center gap-2 rounded-md border border-surface-border bg-page-canvas px-2.5 py-1.5"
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
            title={tr(locale, `RSI · 任务 #${residentRsi.mission}`, `RSI · mission #${residentRsi.mission}`)}
          />
          <div className="space-y-2 p-4">
            <Field
              label={tr(locale, "基线", "Baseline")}
              value={
                <span className="font-mono">
                  {residentRsi.baseline ? residentRsi.baseline.slice(0, 8) : "—"}
                </span>
              }
            />
            {residentRsi.halted && <Field label={tr(locale, "已暂停", "Halted")} value={residentRsi.halted} />}
            <Field
              label={tr(locale, "当前任务", "Task")}
              value={
                residentRsi.open_task
                  ? `#${residentRsi.open_task.id} · ${stateWords(residentRsi.open_task.state)}`
                  : "—"
              }
            />
            {residentRsi.open_task?.last_verdict && (
              <Field label={tr(locale, "最近结论", "Last verdict")} value={residentRsi.open_task.last_verdict} />
            )}
            <Field
              label={tr(locale, "目标", "Objectives")}
              wrap
              value={tr(
                locale,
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

/** A label and its value on one line; `wrap` lets a long value (a list of
 * counts) take more lines instead of being cut off. */
function Field({ label, value, wrap = false }: { label: string; value: ReactNode; wrap?: boolean }) {
  return (
    <div className="flex items-baseline justify-between gap-3">
      <span className="shrink-0 text-label text-muted-foreground">{label}</span>
      <span
        className={cx(
          "min-w-0 text-right text-label text-foreground",
          wrap ? "text-pretty" : "truncate",
        )}
      >
        {value}
      </span>
    </div>
  );
}

function Empty({ text }: { text: string }) {
  return <p className="py-1 text-caption text-faint-foreground">{text}</p>;
}
