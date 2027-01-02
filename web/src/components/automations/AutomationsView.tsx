import {
  Activity,
  CalendarClock,
  CircleAlert,
  CircleDollarSign,
  History,
  PackageCheck,
} from "lucide-react";
import { useEffect, useRef, useState } from "react";

import {
  describeTrigger,
  approveAutomationPublish,
  fetchAutomations,
  peekAutomations,
  postAutomationAct,
  formatUsdMicros,
  isDraftAwaitingPublishDecision,
  type AutomationItem,
  type AutomationState,
  type AutomationsBoard,
  type OutboundState,
  type TimelineRunItem,
} from "../../automations";
import { useStorePoll } from "../../storePoll";
import { Badge, Button, type BadgeTone } from "../aui/kit";
import { BTN_PRIMARY, Card, CardHeader, FOCUS_RING, NoticeBanner, StatTile, ToneChip, cx, tr, useLocale, type Locale } from "../ui";

export function warmAutomations(): Promise<AutomationsBoard> {
  return fetchAutomations(new AbortController().signal);
}

const STATE_TONE: Record<AutomationState["kind"], BadgeTone> = {
  active: "success",
  paused: "warning",
  completed: "neutral",
  auth_revoked: "danger",
  cancelled: "danger",
  stopped: "danger",
};

const STATE_LABEL: Record<AutomationState["kind"], [string, string]> = {
  active: ["运行中", "active"],
  paused: ["已暂停", "paused"],
  completed: ["已完成", "completed"],
  stopped: ["已停止", "stopped"],
  cancelled: ["已取消", "cancelled"],
  auth_revoked: ["授权已撤销", "auth revoked"],
};

const RUN_STATUS_LABEL: Record<TimelineRunItem["status"], [string, string]> = {
  queued: ["排队中", "queued"],
  running: ["执行中", "running"],
  completed: ["已完成", "completed"],
  failed: ["失败", "failed"],
  cancelled: ["已取消", "cancelled"],
  blocked: ["受阻", "blocked"],
};

const OUTBOUND_LABEL: Record<OutboundState["kind"], [string, string]> = {
  not_required: ["无需外发", "no outbound"],
  draft_ready: ["草稿就绪", "draft ready"],
  pending_publish: ["待发布", "pending publish"],
  sending: ["发送中", "sending"],
  outcome_unknown: ["结果待确认", "outcome unknown"],
  verified_published: ["已验证发布", "published"],
  publish_blocked: ["发布受阻", "publish blocked"],
};

function labelOf<K extends string>(
  table: Record<K, [string, string]>,
  key: string,
  locale: Locale,
): string {
  const pair = table[key as K];
  return pair ? tr(locale, pair[0], pair[1]) : key;
}

export function AutomationsView({ canMutate }: { canMutate: boolean }) {
  const { locale, t } = useLocale();
  const [refreshSeq, setRefreshSeq] = useState(0);
  const [busyId, setBusyId] = useState<number | null>(null);
  const [busyRunId, setBusyRunId] = useState<number | null>(null);
  const [actError, setActError] = useState<string | null>(null);
  const actionAbortRef = useRef<AbortController | null>(null);
  useEffect(() => () => {
    actionAbortRef.current?.abort();
    actionAbortRef.current = null;
  }, []);
  const beginAction = () => {
    actionAbortRef.current?.abort();
    const controller = new AbortController();
    actionAbortRef.current = controller;
    setBusyId(null);
    setBusyRunId(null);
    return controller;
  };
  const board = useStorePoll<AutomationsBoard>(
    `automations:${refreshSeq}`,
    fetchAutomations,
    15_000,
    { initial: peekAutomations },
  );

  const runAction = async (id: number, op: "pause" | "resume" | "cancel" | "revoke_auth") => {
    const controller = beginAction();
    setBusyId(id);
    setActError(null);
    try {
      await postAutomationAct({ op, id }, `ui-auto-${op}-${id}-${Date.now()}`, controller.signal);
      if (!controller.signal.aborted) setRefreshSeq((n) => n + 1);
    } catch (err) {
      if (!controller.signal.aborted) setActError(err instanceof Error ? err.message : String(err));
    } finally {
      if (actionAbortRef.current === controller) {
        setBusyId(null);
        setBusyRunId(null);
      }
    }
  };

  const runApprovePublish = async (runId: number) => {
    const controller = beginAction();
    setBusyRunId(runId);
    setActError(null);
    try {
      await approveAutomationPublish(runId, undefined, controller.signal);
      if (!controller.signal.aborted) setRefreshSeq((n) => n + 1);
    } catch (err) {
      if (!controller.signal.aborted) setActError(err instanceof Error ? err.message : String(err));
    } finally {
      if (actionAbortRef.current === controller) {
        setBusyId(null);
        setBusyRunId(null);
      }
    }
  };

  const data = board.data;
  const hasSchedules = Boolean(data && (data.automations.length > 0 || data.timeline.length > 0 || data.summary.decisions_needed.length > 0));
  if (!data && !board.error && !actError) {
    return (
      <section aria-label={t("自动化与定时运行", "Automations & Schedules")}>
        <Card className="flex flex-wrap items-center justify-between gap-2 px-4 py-2.5 text-caption text-muted-foreground">
          <span className="flex items-center gap-2">
            <CalendarClock size={14} className="shrink-0 text-faint-foreground" aria-hidden="true" />
            {t("计划、事件与长期任务：正在同步触发器状态…", "Schedules & event triggers: syncing…")}
          </span>
          <span className="tnum text-micro text-faint-foreground">—</span>
        </Card>
      </section>
    );
  }
  if (data && !hasSchedules && !actError && !board.error) {
    return (
      <section aria-label={t("自动化与定时运行", "Automations & Schedules")}>
        <Card className="flex flex-wrap items-center justify-between gap-2 px-4 py-2.5 text-caption text-muted-foreground">
          <span className="flex items-center gap-2">
            <CalendarClock size={14} className="shrink-0 text-faint-foreground" aria-hidden="true" />
            {t("计划、事件与长期任务：暂无已配置的定时/事件触发器（实时任务线见下方）。", "Schedules & event triggers: none configured yet (live task lines below).")}
          </span>
          <span className="tnum text-micro text-faint-foreground">{t("共 0 项", "0 total")}</span>
        </Card>
      </section>
    );
  }
  const stats = data
    ? [
        [t("总执行", "Total runs"), data.summary.total_runs, <Activity size={12} aria-hidden="true" />] as const,
        [
          t("总费用", "Total cost"),
          formatUsdMicros(data.summary.total_cost_usd_micros),
          <CircleDollarSign size={12} aria-hidden="true" />,
        ] as const,
        ...(data.summary.deliverables.length > 0
          ? [[t("交付成果", "Deliverables"), data.summary.deliverables.length, <PackageCheck size={12} aria-hidden="true" />] as const]
          : []),
        ...(data.summary.decisions_needed.length > 0
          ? [[t("需要决定", "Needs decision"), data.summary.decisions_needed.length, <CircleAlert size={12} aria-hidden="true" />] as const]
          : []),
      ]
    : [];

  return (
    <section
      className="flex flex-col gap-5"
      aria-label={t("自动化与定时运行", "Automations & Schedules")}
    >
      {board.error && (
        <NoticeBanner tone="fail">
          {data
            ? t(`自动化列表刷新失败（当前展示缓存）：${board.error}`, `Failed to refresh automations (showing cached): ${board.error}`)
            : t(`无法读取自动化列表：${board.error}`, `Could not load automations: ${board.error}`)}
        </NoticeBanner>
      )}
      {actError && <NoticeBanner tone="fail">{actError}</NoticeBanner>}

      {data && data.summary.decisions_needed.length > 0 && (
        <Card className="border-warning/35">
          <CardHeader
            icon={<CircleAlert size={14} className="text-warning" />}
            title={t("需要决定的事项", "Decisions Needed")}
            meta={
              <span className="tnum text-caption text-faint-foreground">
                {data.summary.decisions_needed.length}
              </span>
            }
          />
          <ul className="divide-y divide-surface-border text-caption">
            {data.summary.decisions_needed.map((item, idx) => (
              <li
                key={`${item.automation_id}-${item.run_id ?? idx}`}
                className="flex flex-col items-stretch gap-2.5 px-4 py-3 sm:flex-row sm:items-center sm:justify-between"
              >
                <div className="flex min-w-0 items-center gap-2">
                  <ToneChip tone="warn" className="h-6 px-2.5 text-caption">
                    {item.category === "draft_awaiting_publish"
                      ? t("草稿待发布", "draft awaiting publish")
                      : item.category === "budget_exceeded"
                        ? t("预算超限", "budget exceeded")
                        : item.category === "auth_revoked"
                          ? t("授权已撤销", "auth revoked")
                          : item.category}
                  </ToneChip>
                  <span className="min-w-0 break-words">{item.summary}</span>
                </div>
                {canMutate && isDraftAwaitingPublishDecision(item) && (
                  <button
                    type="button"
                    className={cx(BTN_PRIMARY, FOCUS_RING, "max-sm:w-full")}
                    data-testid={`approve-publish-${item.run_id}`}
                    disabled={busyRunId === item.run_id}
                    onClick={() => void runApprovePublish(item.run_id)}
                  >
                    {busyRunId === item.run_id
                      ? t("审批中…", "Approving…")
                      : t("批准发布", "Approve publish")}
                  </button>
                )}
              </li>
            ))}
          </ul>
        </Card>
      )}

      {stats.length > 0 && (
        <div
          className={`grid grid-cols-2 gap-3 [&>*]:min-w-0 ${
            stats.length >= 4 ? "sm:grid-cols-4" : stats.length === 3 ? "sm:grid-cols-3" : "sm:grid-cols-2"
          }`}
        >
          {stats.map(([label, val, icon], idx) => (
            <StatTile
              key={label}
              icon={icon}
              label={label}
              value={val}
              className={stats.length === 3 && idx === 2 ? "col-span-2 sm:col-span-1" : undefined}
            />
          ))}
        </div>
      )}

      <Card>
        <CardHeader
          icon={<CalendarClock size={14} />}
          title={t("计划、事件与长期任务", "Schedules, Events & Long-Running Goals")}
          meta={
            data && (
              <span className="tnum text-caption text-faint-foreground">
                {t(`共 ${data.automations.length} 项`, `${data.automations.length} total`)}
              </span>
            )
          }
        />
        {!data ? (
          <p className="px-4 py-4 text-caption text-faint-foreground">
            {board.error
              ? t("读取自动化配置失败。", "Failed to load automation schedules.")
              : t("正在读取自动化配置…", "Loading automation schedules…")}
          </p>
        ) : data.automations.length === 0 ? (
          <p className="px-4 py-4 text-caption text-muted-foreground">
            {t("暂无已配置的自动化任务。", "No automations configured yet.")}
          </p>
        ) : (
          <div className="divide-y divide-surface-border">
            {data.automations.map((item: AutomationItem) => {
              const kind = item.state.kind;
              const actions: ReadonlyArray<
                readonly ["pause" | "resume" | "cancel" | "revoke_auth", string, "secondary" | "ghost", string?]
              > = [
                ...(kind === "active" ? [["pause", t("暂停", "Pause"), "secondary"] as const] : []),
                ...(kind === "paused" ? [["resume", t("恢复", "Resume"), "secondary"] as const] : []),
                ...(kind !== "cancelled" && kind !== "completed"
                  ? [["cancel", t("取消", "Cancel"), "ghost"] as const]
                  : []),
                ...(kind !== "auth_revoked"
                  ? [["revoke_auth", t("撤销授权", "Revoke auth"), "ghost", "text-destructive hover:bg-fail-tint/60 hover:text-destructive"] as const]
                  : []),
              ];
              return (
                <div key={item.id} className="flex flex-wrap items-center justify-between gap-3 px-4 py-3">
                  <div className="min-w-0 flex-1 space-y-1">
                    <div className="flex flex-wrap items-center gap-2">
                      <span className="font-medium text-foreground">{item.name}</span>
                      <Badge tone={STATE_TONE[kind] ?? "neutral"}>
                        {labelOf(STATE_LABEL, kind, locale)}
                      </Badge>
                      <Badge tone="neutral">
                        {item.paid_auth.kind === "subscription_only"
                          ? t("仅订阅", "subscription-only")
                          : `${t("付费上限", "paid")} <= ${formatUsdMicros(item.paid_auth.max_usd_micros)}`}
                      </Badge>
                      <Badge tone="neutral">
                        {item.outbound_auth.kind === "draft_only"
                          ? t("仅草稿", "draft-only")
                          : `${t("可发布", "publish")}:${item.outbound_auth.channel}`}
                      </Badge>
                    </div>
                    <div className="tnum flex flex-wrap items-center gap-x-1.5 gap-y-0.5 text-caption text-muted-foreground">
                      <span>#{item.id}</span>
                      <span aria-hidden="true">·</span>
                      <span>{t(`项目 #${item.mission_id}`, `mission #${item.mission_id}`)}</span>
                      <span aria-hidden="true">·</span>
                      <span className="whitespace-nowrap font-mono text-micro">
                        {describeTrigger(item.trigger_spec, locale)}
                      </span>
                      <span aria-hidden="true">·</span>
                      <span className="whitespace-nowrap">
                        {t("轮次", "rounds")} {item.rounds_completed}
                      </span>
                      <span aria-hidden="true">·</span>
                      <span className="whitespace-nowrap">{formatUsdMicros(item.spent_usd_micros)}</span>
                    </div>
                  </div>
                  {canMutate && (
                    <div className="flex w-full flex-wrap items-center gap-1 sm:w-auto">
                      {actions.map(([op, label, variant, extraCls]) => (
                        <Button
                          key={op}
                          size="sm"
                          variant={variant}
                          className={extraCls}
                          disabled={busyId === item.id}
                          onClick={() => void runAction(item.id, op)}
                        >
                          {label}
                        </Button>
                      ))}
                    </div>
                  )}
                </div>
              );
            })}
          </div>
        )}
        {data && data.timeline.length > 0 && (
          <div className="border-t border-surface-border">
            <div className="flex items-center justify-between gap-2 bg-inset/45 px-4 py-2 text-micro font-medium text-muted-foreground">
              <span className="inline-flex items-center gap-1.5">
                <History size={12} aria-hidden="true" className="text-faint-foreground" />
                {t("近期触发记录", "Recent trigger runs")}
              </span>
              <span className="tnum text-faint-foreground">
                {t(`${data.timeline.length} 条`, `${data.timeline.length}`)}
              </span>
            </div>
            <div className="divide-y divide-surface-border text-caption">
              {data.timeline.map((run) => (
                <div key={run.run_id} className="flex flex-wrap items-center justify-between gap-2 px-4 py-2.5">
                  <div className="min-w-0 flex-1">
                    <span className="font-medium text-foreground">{run.automation_name}</span>{" "}
                    <span className="text-muted-foreground">
                      ({run.slot_label ?? run.dedup_key})
                    </span>
                    {run.task_id !== null && (
                      <span className="ml-2 text-muted-foreground">
                        {t(`任务 #${run.task_id}`, `task #${run.task_id}`)}
                      </span>
                    )}
                    {run.deliverable_ref && (
                      <span className="ml-2 font-mono text-micro text-foreground">
                        {run.deliverable_ref}
                      </span>
                    )}
                  </div>
                  <div className="flex flex-wrap items-center gap-2">
                    <Badge
                      tone={
                        run.status === "completed"
                          ? "success"
                          : run.status === "blocked"
                            ? "warning"
                            : run.status === "failed"
                              ? "danger"
                              : "neutral"
                      }
                    >
                      {labelOf(RUN_STATUS_LABEL, run.status, locale)}
                    </Badge>
                    <Badge tone="neutral">{labelOf(OUTBOUND_LABEL, run.outbound_state.kind, locale)}</Badge>
                    <span className="tnum font-mono">{formatUsdMicros(run.cost_usd_micros)}</span>
                  </div>
                </div>
              ))}
            </div>
          </div>
        )}
      </Card>
    </section>
  );
}
