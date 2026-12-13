import { useState } from "react";

import {
  describeTrigger,
  formatUsdMicros,
  isDraftAwaitingPublishDecision,
  type AutomationItem,
  type AutomationsBoard,
} from "../../automations";
import { approveAutomationPublish, fetchAutomations, peekAutomations, postAutomationAct } from "../../automationsApi";
import { useStorePoll } from "../../storePoll";
import { tr, useLocale } from "../ui";
import { Badge, type BadgeTone } from "../ui/badge";
import { Button } from "../ui/button";
import { Card } from "../ui/card";

interface AutomationsViewProps {
  canMutate: boolean;
}

/** Warm `/api/automations` on hover/idle prefetch. */
export function warmAutomations(): Promise<AutomationsBoard> {
  return fetchAutomations(new AbortController().signal);
}

function stateTone(kind: AutomationItem["state"]["kind"]): BadgeTone {
  switch (kind) {
    case "active":
      return "success";
    case "paused":
      return "warning";
    case "auth_revoked":
    case "cancelled":
    case "stopped":
      return "danger";
    default:
      return "neutral";
  }
}

export function AutomationsView({ canMutate }: AutomationsViewProps) {
  const { locale } = useLocale();
  const [refreshSeq, setRefreshSeq] = useState(0);
  const [busyId, setBusyId] = useState<number | null>(null);
  const [busyRunId, setBusyRunId] = useState<number | null>(null);
  const [actError, setActError] = useState<string | null>(null);
  const board = useStorePoll<AutomationsBoard>(
    `automations:${refreshSeq}`,
    fetchAutomations,
    15_000,
    { initial: peekAutomations },
  );

  const runAction = async (id: number, op: "pause" | "resume" | "cancel" | "revoke_auth") => {
    setBusyId(id);
    setActError(null);
    try {
      await postAutomationAct({ op, id }, `ui-auto-${op}-${id}-${Date.now()}`);
      setRefreshSeq((n) => n + 1);
    } catch (error) {
      setActError(error instanceof Error ? error.message : String(error));
    } finally {
      setBusyId(null);
    }
  };

  const runApprovePublish = async (runId: number) => {
    setBusyRunId(runId);
    setActError(null);
    try {
      await approveAutomationPublish(runId);
      setRefreshSeq((n) => n + 1);
    } catch (error) {
      setActError(error instanceof Error ? error.message : String(error));
    } finally {
      setBusyRunId(null);
    }
  };

  const data = board.data;
  return (
    <section className="space-y-4" aria-label={tr(locale, "自动化与定时运行", "Automations & Schedules")}>
      {actError && (
        <div className="rounded-md border border-danger/40 bg-danger/10 px-3 py-2 text-caption text-danger">
          {actError}
        </div>
      )}

      {data && (
        <div className="grid grid-cols-2 gap-3 sm:grid-cols-4">
          <Card className="p-3">
            <div className="text-micro text-muted-foreground">{tr(locale, "总执行", "Total runs")}</div>
            <div className="text-heading font-semibold">{data.summary.total_runs}</div>
          </Card>
          <Card className="p-3">
            <div className="text-micro text-muted-foreground">{tr(locale, "总费用", "Total cost")}</div>
            <div className="text-heading font-semibold">{formatUsdMicros(data.summary.total_cost_usd_micros)}</div>
          </Card>
          <Card className="p-3">
            <div className="text-micro text-muted-foreground">{tr(locale, "交付成果", "Deliverables")}</div>
            <div className="text-heading font-semibold">{data.summary.deliverables.length}</div>
          </Card>
          <Card className="p-3">
            <div className="text-micro text-muted-foreground">{tr(locale, "需要决定", "Needs decision")}</div>
            <div className="text-heading font-semibold">{data.summary.decisions_needed.length}</div>
          </Card>
        </div>
      )}

      <Card className="p-4 space-y-3">
        <h2 className="text-body font-semibold">
          {tr(locale, "计划、事件与长期任务", "Schedules, Events & Long-Running Goals")}
        </h2>
        {!data || data.automations.length === 0 ? (
          <p className="text-caption text-muted-foreground">
            {tr(locale, "暂无已配置的自动化任务。", "No automations configured yet.")}
          </p>
        ) : (
          <div className="divide-y divide-border">
            {data.automations.map((item) => (
              <div key={item.id} className="flex flex-wrap items-center justify-between gap-3 py-2.5">
                <div className="space-y-1">
                  <div className="flex flex-wrap items-center gap-2">
                    <span className="font-medium text-foreground">{item.name}</span>
                    <Badge tone={stateTone(item.state.kind)}>{item.state.kind}</Badge>
                    <Badge tone="neutral">
                      {item.paid_auth.kind === "subscription_only"
                        ? tr(locale, "仅订阅", "subscription-only")
                        : `paid <= ${formatUsdMicros(item.paid_auth.max_usd_micros)}`}
                    </Badge>
                    <Badge tone="neutral">
                      {item.outbound_auth.kind === "draft_only"
                        ? tr(locale, "仅草稿", "draft-only")
                        : `publish:${item.outbound_auth.channel}`}
                    </Badge>
                  </div>
                  <div className="text-caption text-muted-foreground">
                    #{item.id} · mission #{item.mission_id} · {describeTrigger(item.trigger_spec)} ·{" "}
                    {tr(locale, "轮次", "rounds")} {item.rounds_completed} ·{" "}
                    {formatUsdMicros(item.spent_usd_micros)}
                  </div>
                </div>
                {canMutate && (
                  <div className="flex flex-wrap gap-1.5">
                    {item.state.kind === "active" && (
                      <Button
                        size="sm"
                        variant="secondary"
                        disabled={busyId === item.id}
                        onClick={() => void runAction(item.id, "pause")}
                      >
                        {tr(locale, "暂停", "Pause")}
                      </Button>
                    )}
                    {item.state.kind === "paused" && (
                      <Button
                        size="sm"
                        variant="secondary"
                        disabled={busyId === item.id}
                        onClick={() => void runAction(item.id, "resume")}
                      >
                        {tr(locale, "恢复", "Resume")}
                      </Button>
                    )}
                    {item.state.kind !== "cancelled" && item.state.kind !== "completed" && (
                      <Button
                        size="sm"
                        variant="secondary"
                        disabled={busyId === item.id}
                        onClick={() => void runAction(item.id, "cancel")}
                      >
                        {tr(locale, "取消", "Cancel")}
                      </Button>
                    )}
                    {item.state.kind !== "auth_revoked" && (
                      <Button
                        size="sm"
                        variant="destructive"
                        disabled={busyId === item.id}
                        onClick={() => void runAction(item.id, "revoke_auth")}
                      >
                        {tr(locale, "撤销授权", "Revoke auth")}
                      </Button>
                    )}
                  </div>
                )}
              </div>
            ))}
          </div>
        )}
      </Card>

      {data && data.summary.decisions_needed.length > 0 && (
        <Card className="p-4 space-y-2">
          <h2 className="text-body font-semibold">
            {tr(locale, "需要决定的事项", "Decisions Needed")}
          </h2>
          <ul className="space-y-1.5 text-caption">
            {data.summary.decisions_needed.map((item, idx) => (
              <li key={`${item.automation_id}-${item.run_id ?? idx}`} className="flex flex-wrap items-center justify-between gap-2">
                <div className="flex min-w-0 items-start gap-2">
                  <Badge tone="warning">{item.category}</Badge>
                  <span className="min-w-0 break-words">{item.summary}</span>
                </div>
                {canMutate && isDraftAwaitingPublishDecision(item) && (
                  <Button
                    size="sm"
                    variant="secondary"
                    data-testid={`approve-publish-${item.run_id}`}
                    disabled={busyRunId === item.run_id}
                    onClick={() => void runApprovePublish(item.run_id)}
                  >
                    {busyRunId === item.run_id
                      ? tr(locale, "审批中…", "Approving…")
                      : tr(locale, "批准发布", "Approve publish")}
                  </Button>
                )}
              </li>
            ))}
          </ul>
        </Card>
      )}

      {data && (
        <Card className="p-4 space-y-2">
          <h2 className="text-body font-semibold">
            {tr(locale, "执行时间线与成果", "Execution Timeline & Deliverables")}
          </h2>
          {data.timeline.length === 0 ? (
            <p className="text-caption text-muted-foreground">
              {tr(locale, "尚无执行记录。", "No executions recorded yet.")}
            </p>
          ) : (
            <div className="divide-y divide-border text-caption">
              {data.timeline.map((run) => (
                <div key={run.run_id} className="flex flex-wrap items-center justify-between gap-2 py-2">
                  <div>
                    <span className="font-medium text-foreground">{run.automation_name}</span>{" "}
                    <span className="text-muted-foreground">
                      ({run.slot_label ?? run.dedup_key})
                    </span>
                    {run.task_id !== null && (
                      <span className="ml-2 text-muted-foreground">task #{run.task_id}</span>
                    )}
                    {run.deliverable_ref && (
                      <span className="ml-2 font-mono text-micro text-foreground">
                        {run.deliverable_ref}
                      </span>
                    )}
                  </div>
                  <div className="flex items-center gap-2">
                    <Badge tone={run.status === "completed" ? "success" : run.status === "blocked" ? "warning" : "neutral"}>
                      {run.status}
                    </Badge>
                    <Badge tone="neutral">{run.outbound_state.kind}</Badge>
                    <span className="font-mono">{formatUsdMicros(run.cost_usd_micros)}</span>
                  </div>
                </div>
              ))}
            </div>
          )}
        </Card>
      )}
    </section>
  );
}
