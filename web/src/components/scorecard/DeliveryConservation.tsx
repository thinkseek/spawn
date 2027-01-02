import { AlertTriangle, CheckCircle2, Layers, Scale, ShieldAlert } from "lucide-react";

import { peekApi } from "../../api";
import { formatUsd } from "../../cost";
import {
  EVENT_DOMAIN_LABELS,
  WALL_PHASE_KEYS,
  WALL_PHASE_LABELS,
  fetchDeliveryScorecard,
  formatSpan,
  msTitle,
  normalizeDeliveryScorecard,
  say,
  scorecardQuery,
  type DeliveryScorecard,
  type ScorecardQuery,
} from "../../scorecard";
import { formatDecimal } from "../../scorecardFormat";
import { useStorePoll } from "../../storePoll";
import {
  Card,
  CardHeader,
  FoldSection,
  NoticeBanner,
  cx,
  useLocale,
} from "../ui";

const POLL_MS = 60_000;
const PHASE_BAR_TONES = [
  "bg-info",
  "bg-success",
  "bg-warning",
  "bg-destructive/75",
  "bg-info/65",
  "bg-success/65",
  "bg-warning/65",
  "bg-muted-foreground/50",
  "bg-info/40",
  "bg-muted-foreground/35",
] as const;
const DOMAIN_BAR_TONES = ["bg-success", "bg-warning", "bg-info", "bg-destructive/80"] as const;

const pctText = (rate: number | null): string =>
  rate === null || !Number.isFinite(rate) ? "—" : `${formatDecimal(rate * 100, 1)}%`;

const shareOf = (part: number, total: number): number =>
  total > 0 ? Math.max(0, Math.min(100, (part / total) * 100)) : 0;

const kindSummary = (byKind: Record<string, number>): string => {
  const entries = Object.entries(byKind)
    .filter(([, n]) => n > 0)
    .sort((a, b) => b[1] - a[1]);
  return entries.length > 0 ? entries.map(([k, n]) => `${k}=${n}`).join(", ") : "none";
};

function LawBadge({ ok, label }: { ok: boolean; label: string }) {
  return (
    <span
      className={cx(
        "inline-flex items-center gap-1 rounded-md px-1.5 py-0.5 text-micro font-medium ring-1 ring-inset",
        ok
          ? "bg-ok-tint text-success ring-success/25"
          : "bg-fail-tint text-destructive ring-destructive/25",
      )}
    >
      {ok ? <CheckCircle2 size={11} aria-hidden="true" /> : <ShieldAlert size={11} aria-hidden="true" />}
      <span>{label}</span>
    </span>
  );
}

export function DeliveryConservationBody({ report }: { report: DeliveryScorecard }) {
  const { locale, t } = useLocale();
  const ov = report.overall;
  const cov = report.coverage;
  const ev = ov.events;
  const actEv = report.activity_window.events;
  const cleanIntent = report.intent_drift.length === 0;

  return (
    <div
      data-testid="delivery-conservation-body"
      className="flex min-w-0 flex-col gap-4"
    >
      <Card data-testid="delivery-coverage-card">
        <CardHeader
          icon={<Scale size={14} />}
          title={t("交付结果与守恒律", "Delivery outcome & conservation")}
          meta={
            <>
              <LawBadge
                ok={ov.wall_law_ok && ev.law_ok}
                label={
                  ov.wall_law_ok && ev.law_ok
                    ? t("两条守恒律成立", "Both laws hold")
                    : t("守恒律被破坏", "Law broken")
                }
              />
              <span
                data-testid="delivery-intent-status"
                data-drift-count={report.intent_drift.length}
                className={cx(
                  "inline-flex items-center gap-1 rounded-md px-1.5 py-0.5 text-micro font-medium ring-1 ring-inset",
                  cleanIntent
                    ? "bg-ok-tint text-success ring-success/25"
                    : "bg-fail-tint text-destructive ring-destructive/25",
                )}
              >
                {cleanIntent
                  ? t("意图漂移 0", "Intent drift 0")
                  : t(`${report.intent_drift.length} 项意图漂移`, `${report.intent_drift.length} intent drift(s)`)}
              </span>
            </>
          }
        />

        <div className="grid grid-cols-2 gap-2.5 p-3 sm:grid-cols-3 sm:p-4 xl:grid-cols-5">
          <div className="rounded-control bg-inset/55 p-3">
            <div className="text-caption text-muted-foreground">{t("分类覆盖率", "Classification coverage")}</div>
            <div className="tnum mt-1 font-mono text-display-sm font-semibold text-foreground">
              {pctText(cov.coverage_rate)}
            </div>
            <div className="mt-1 text-micro text-faint-foreground">
              {cov.classified_tasks}/{cov.window_tasks} · {t(`目标 ≥${formatDecimal(cov.target_coverage_rate * 100, 0)}%`, `target ≥${formatDecimal(cov.target_coverage_rate * 100, 0)}%`)}
              {cov.meets_target === false && (
                <span className="ml-1 font-medium text-warning">{t("低于目标", "below target")}</span>
              )}
            </div>
          </div>

          <div className="rounded-control bg-inset/55 p-3">
            <div className="text-caption text-muted-foreground">{t("交付成功率", "Delivery success")}</div>
            <div className="tnum mt-1 font-mono text-display-sm font-semibold text-foreground">
              {pctText(ov.success_rate)}
            </div>
            <div className="tnum mt-1 text-micro text-faint-foreground">
              {t(`落地 ${ov.accepted_tasks}/${ov.closed_tasks}`, `landed ${ov.accepted_tasks}/${ov.closed_tasks}`)} · p50 {formatSpan(ov.delivery_p50_ms)} / p95 {formatSpan(ov.delivery_p95_ms)}
            </div>
          </div>

          <div className="rounded-control bg-inset/55 p-3">
            <div className="text-caption text-muted-foreground" title={t("已取消 agent 租约的执行空转时长（agent_cancelled_lease_dangle_ms）", "Cancelled agent lease dangle (agent_cancelled_lease_dangle_ms)")}>
              {t("取消租约空转", "Lease dangle")}
            </div>
            <div
              data-testid="delivery-lease-dangle"
              className={cx(
                "tnum mt-1 font-mono text-display-sm font-semibold",
                ov.compute_ms.agent_cancelled_lease_dangle_ms > 0 ? "text-warning" : "text-foreground",
              )}
              title={msTitle(ov.compute_ms.agent_cancelled_lease_dangle_ms)}
            >
              {formatSpan(ov.compute_ms.agent_cancelled_lease_dangle_ms)}
            </div>
            <div className="tnum mt-1 text-micro text-faint-foreground">
              {t(`取消任务 ${ov.job_counts.agent_cancelled_jobs ?? 0} · 死信 ${ov.job_counts.agent_dead_letter_jobs ?? 0}`, `cancelled ${ov.job_counts.agent_cancelled_jobs ?? 0} · dead-letter ${ov.job_counts.agent_dead_letter_jobs ?? 0}`)}
            </div>
          </div>

          <div className="rounded-control bg-inset/55 p-3">
            <div className="text-caption text-muted-foreground" title="cancelled_sunk_usd">
              {t("取消沉没成本", "Cancelled sunk cost")}
            </div>
            <div
              data-testid="delivery-cancelled-sunk-usd"
              className={cx(
                "tnum mt-1 font-mono text-display-sm font-semibold",
                ov.cost.cancelled_sunk_usd > 0 ? "text-destructive" : "text-foreground",
              )}
            >
              {formatUsd(ov.cost.cancelled_sunk_usd)}
            </div>
            <div className="tnum mt-1 text-micro text-faint-foreground">
              {t(`落地 ${formatUsd(ov.cost.landed_usd)} · 在途 ${formatUsd(ov.cost.in_flight_usd)}`, `landed ${formatUsd(ov.cost.landed_usd)} · in-flight ${formatUsd(ov.cost.in_flight_usd)}`)}
            </div>
          </div>

          <div className="rounded-control bg-inset/55 p-3 max-xl:col-span-2">
            <div className="text-caption text-muted-foreground" title="rework_tasks_usd">
              {t("返工任务成本", "Rework task spend")}
            </div>
            <div
              data-testid="delivery-rework-tasks-usd"
              className={cx(
                "tnum mt-1 font-mono text-display-sm font-semibold",
                ov.cost.rework_tasks_usd > 0 ? "text-warning" : "text-foreground",
              )}
            >
              {formatUsd(ov.cost.rework_tasks_usd)}
            </div>
            <div className="tnum mt-1 text-micro text-faint-foreground">
              {t(`窗口总花费 ${formatUsd(ov.cost.total_usd)}`, `window spend ${formatUsd(ov.cost.total_usd)}`)}
            </div>
          </div>
        </div>

        {!cleanIntent && (
          <ul className="mx-3 mb-3 space-y-1.5 rounded-md border border-destructive/25 bg-fail-tint/30 p-3 text-caption sm:mx-4 sm:mb-4" role="alert">
            {report.intent_drift.map((d) => (
              <li key={`${d.witness_id}-${d.metric}`} className="flex flex-wrap items-baseline gap-x-2">
                <AlertTriangle size={12} className="shrink-0 self-center text-destructive" aria-hidden="true" />
                <span className="font-mono font-medium text-destructive">
                  {d.metric}: {d.observed} &gt; {d.max_violation}
                </span>
                <span className="text-muted-foreground">{d.claim || d.witness_id}</span>
              </li>
            ))}
          </ul>
        )}
      </Card>

      <div className="grid grid-cols-1 gap-4 lg:grid-cols-2 [&>*]:min-w-0">
        <Card data-testid="delivery-wall-card" className="flex flex-col">
          <CardHeader
            icon={<Layers size={14} />}
            title={t("轴 1 · 10 相位墙钟守恒", "Axis 1 · 10-phase wall clock")}
            meta={
              <>
                <LawBadge
                  ok={ov.wall_law_ok}
                  label={ov.wall_law_ok ? t("相位守恒", "Wall conserved") : t("相位不守恒", "Wall gap")}
                />
                <span
                  title="wall_gap_ms"
                  className={cx("tnum font-mono text-micro", ov.wall_gap_ms === 0 ? "text-muted-foreground" : "text-destructive")}
                >
                  {t(`偏差 ${ov.wall_gap_ms}ms`, `wall_gap=${ov.wall_gap_ms}ms`)}
                </span>
              </>
            }
          />
          <div className="flex flex-1 flex-col gap-3 p-3 sm:p-4">
            <div className="flex h-2 w-full overflow-hidden rounded-full bg-muted" aria-hidden="true">
              {ov.wall_clock_ms.phases.map((p, idx) => (
                <div
                  key={p.key}
                  className={cx("h-full", PHASE_BAR_TONES[idx % PHASE_BAR_TONES.length])}
                  style={{ width: `${shareOf(p.ms, ov.wall_clock_ms.total_ms)}%` }}
                  title={`${say(locale, WALL_PHASE_LABELS[p.key])}: ${formatSpan(p.ms)}`}
                />
              ))}
              {ov.wall_clock_ms.unaccounted_ms > 0 && (
                <div
                  className="h-full bg-destructive"
                  style={{ width: `${shareOf(ov.wall_clock_ms.unaccounted_ms, ov.wall_clock_ms.total_ms)}%` }}
                  title={`unaccounted_ms: ${formatSpan(ov.wall_clock_ms.unaccounted_ms)}`}
                />
              )}
            </div>
            <ul className="divide-y divide-surface-border/70">
              {ov.wall_clock_ms.phases.map((p) => (
                <li
                  key={p.key}
                  data-testid="delivery-phase-row"
                  data-phase={p.key}
                  className="flex items-baseline justify-between gap-2 py-1 text-caption"
                >
                  <span className="flex min-w-0 items-center gap-1.5 truncate text-muted-foreground">
                    <span
                      aria-hidden="true"
                      className={cx("size-2 shrink-0 rounded-full", PHASE_BAR_TONES[WALL_PHASE_KEYS.indexOf(p.key) % PHASE_BAR_TONES.length])}
                    />
                    <span className="truncate" title={p.key}>{say(locale, WALL_PHASE_LABELS[p.key])}</span>
                  </span>
                  <span className="tnum shrink-0 font-mono text-foreground" title={msTitle(p.ms)}>
                    {formatSpan(p.ms)}
                    <span className="ml-2 text-micro text-faint-foreground">
                      {formatDecimal(shareOf(p.ms, ov.wall_clock_ms.total_ms), 1)}%
                    </span>
                  </span>
                </li>
              ))}
              <li className="flex items-baseline justify-between gap-2 py-1 text-caption">
                <span className="text-muted-foreground" title="unaccounted_ms">{t("未归因时长", "Unaccounted")}</span>
                <span className="tnum font-mono text-foreground">{formatSpan(ov.wall_clock_ms.unaccounted_ms)}</span>
              </li>
            </ul>
            <p className="tnum mt-auto border-t border-surface-border pt-2 text-micro text-faint-foreground">
              {t(
                `Σ10 相位 ${formatSpan(ov.wall_clock_ms.accounted_ms)} + 未归因 ${formatSpan(ov.wall_clock_ms.unaccounted_ms)} = ${formatSpan(ov.wall_clock_ms.total_ms)}`,
                `Σ10 phases ${formatSpan(ov.wall_clock_ms.accounted_ms)} + unaccounted ${formatSpan(ov.wall_clock_ms.unaccounted_ms)} = ${formatSpan(ov.wall_clock_ms.total_ms)}`,
              )}
            </p>
          </div>
        </Card>

        <Card data-testid="delivery-events-card" className="flex flex-col">
          <CardHeader
            icon={<Scale size={14} />}
            title={t("轴 4 · 四责任域事件守恒", "Axis 4 · 4-domain event conservation")}
            meta={
              <>
                <LawBadge
                  ok={ev.law_ok && ev.unclassified_count === 0}
                  label={ev.law_ok && ev.unclassified_count === 0 ? t("分类完备", "Fully classified") : ev.law_ok ? t("含未分类", "Has unclassified") : t("计数不平", "Count mismatch")}
                />
                <span className="tnum text-micro text-muted-foreground">{t(`共 ${ev.total} 条`, `total=${ev.total}`)}</span>
              </>
            }
          />
          <div className="flex flex-1 flex-col gap-3 p-3 sm:p-4">
            <ul className="space-y-2.5">
              {ev.domains.map((d, idx) => (
                <li key={d.key} data-testid="delivery-domain-row" data-domain={d.key}>
                  <div className="flex items-baseline justify-between gap-2 text-caption">
                    <span className="truncate font-medium text-foreground" title={kindSummary(d.by_kind)}>
                      {say(locale, EVENT_DOMAIN_LABELS[d.key])}
                    </span>
                    <span className="tnum font-mono text-foreground">
                      {d.count} <span className="text-micro text-faint-foreground">({formatDecimal(shareOf(d.count, ev.total), 1)}%)</span>
                    </span>
                  </div>
                  <div className="mt-1 h-1.5 w-full overflow-hidden rounded-full bg-muted" aria-hidden="true">
                    <div className={cx("h-full", DOMAIN_BAR_TONES[idx % DOMAIN_BAR_TONES.length])} style={{ width: `${shareOf(d.count, ev.total)}%` }} />
                  </div>
                </li>
              ))}
            </ul>
            <div className="flex items-center justify-between gap-2 rounded-md bg-inset/60 px-2.5 py-2 text-caption">
              <span className="text-muted-foreground" title="unclassified">{t("未分类", "Unclassified")}</span>
              <span data-testid="delivery-unclassified-count" className={cx("tnum font-mono font-semibold", ev.unclassified_count > 0 ? "text-destructive" : "text-success")}>
                {ev.unclassified_count}
              </span>
            </div>
            {/* Axes 2/3/5/6 compact ledger embedded to balance Axis-1 card density */}
            <dl
              data-testid="delivery-secondary-axes"
              className="grid grid-cols-1 gap-2 border-t border-surface-border/70 pt-3 text-caption sm:grid-cols-2"
            >
              <div className="rounded-md bg-inset/45 px-2.5 py-2">
                <dt className="text-micro text-faint-foreground">{t("排队时长", "Queue wait")}</dt>
                <dd className="tnum mt-0.5 font-mono text-foreground">
                  {t("代理", "agent")} {formatSpan(ov.queue_ms.agent_queue_ms)} · {t("门禁", "gate")} {formatSpan(ov.queue_ms.gate_queue_ms)}
                </dd>
              </div>
              <div className="rounded-md bg-inset/45 px-2.5 py-2">
                <dt className="text-micro text-faint-foreground">{t("人工 / 系统 / 歧义介入", "Human / system / ambiguous")}</dt>
                <dd className="tnum mt-0.5 font-mono text-foreground">
                  {ov.actors.human} / {ov.actors.system} / {ov.actors.ambiguous}
                </dd>
              </div>
              <div
                className={cx(
                  "rounded-md bg-inset/45 px-2.5 py-2",
                  report.activity_window.cost.total_usd == null && "sm:col-span-2",
                )}
                title={t("窗口内独立活动事件视图（不受 cohort 过滤）", "Independent window-wide activity view (not cohort-filtered)")}
              >
                <dt className="text-micro text-faint-foreground">{t("活动窗事件", "Activity window events")}</dt>
                <dd className="tnum mt-0.5 font-mono text-foreground">
                  {actEv.total} · {t("未分类", "unclassified")}{" "}
                  <span className={actEv.unclassified_count > 0 ? "font-semibold text-destructive" : "text-success"}>
                    {actEv.unclassified_count}
                  </span>
                </dd>
              </div>
              {report.activity_window.cost.total_usd != null && (
                <div className="rounded-md bg-inset/45 px-2.5 py-2">
                  <dt className="text-micro text-faint-foreground">{t("活动窗花费", "Activity window spend")}</dt>
                  <dd className="tnum mt-0.5 font-mono text-foreground">{formatUsd(report.activity_window.cost.total_usd)}</dd>
                </div>
              )}
            </dl>
            <p className="tnum mt-auto border-t border-surface-border pt-2 text-micro text-faint-foreground">
              {t(
                `Σ4 责任域 ${ev.classified_count} + 未分类 ${ev.unclassified_count} = 共 ${ev.total}`,
                `Σ4 domains ${ev.classified_count} + unclassified ${ev.unclassified_count} = total ${ev.total}`,
              )}
            </p>
          </div>
        </Card>
      </div>

      {report.by_task_type.length > 0 && (
        <Card className="min-w-0">
          <CardHeader title={t("按任务类型拆分", "By task type")} />
          <div className="overflow-x-auto">
            <table className="tnum w-full min-w-[820px] border-collapse text-caption">
              <thead>
                <tr className="border-b border-surface-border text-left text-micro text-faint-foreground">
                  <th className="px-4 py-2 font-medium">{t("任务类型", "Task type")}</th>
                  <th className="px-3 py-2 text-right font-medium">{t("落地/关闭", "Acc/clos")}</th>
                  <th className="px-3 py-2 text-right font-medium">{t("成功率", "Rate")}</th>
                  <th className="px-3 py-2 text-right font-medium">p50/p95</th>
                  <th className="px-3 py-2 text-right font-medium">{t("租约空转", "Dangle")}</th>
                  <th className="px-3 py-2 text-right font-medium">{t("沉没成本", "Sunk $")}</th>
                  <th className="px-3 py-2 text-right font-medium">{t("返工成本", "Rework $")}</th>
                  <th className="px-4 py-2 text-right font-medium" title="unclassified">{t("未分类", "Unclassified")}</th>
                </tr>
              </thead>
              <tbody className="divide-y divide-surface-border">
                {report.by_task_type.map((row) => (
                  <tr key={row.task_type} data-testid="delivery-task-type-row" className="text-foreground">
                    <td className="px-4 py-2 font-mono text-caption">{row.task_type}</td>
                    <td className="px-3 py-2 text-right">{row.accepted_tasks}/{row.closed_tasks}</td>
                    <td className="px-3 py-2 text-right">{pctText(row.success_rate)}</td>
                    <td className="px-3 py-2 text-right">{formatSpan(row.delivery_p50_ms)}/{formatSpan(row.delivery_p95_ms)}</td>
                    <td className="px-3 py-2 text-right">{formatSpan(row.compute_ms.agent_cancelled_lease_dangle_ms)}</td>
                    <td className="px-3 py-2 text-right">{formatUsd(row.cost.cancelled_sunk_usd)}</td>
                    <td className="px-3 py-2 text-right">{formatUsd(row.cost.rework_tasks_usd)}</td>
                    <td className={cx("px-4 py-2 text-right", row.events.unclassified_count > 0 ? "text-destructive" : "text-muted-foreground")}>{row.events.unclassified_count}</td>
                  </tr>
                ))}
              </tbody>
            </table>
          </div>
        </Card>
      )}

      {report.signal_limitations.length > 0 && (
        <FoldSection title={t("信号边界与口径说明", "Signal limitations & semantics")} className="px-1">
          <ul className="list-disc space-y-1 pl-4 text-micro text-muted-foreground">
            {report.signal_limitations.map((note) => (
              <li key={note}>{note}</li>
            ))}
          </ul>
        </FoldSection>
      )}
    </div>
  );
}

export function DeliveryOutcomeSection({ query }: { query: ScorecardQuery }) {
  const { t } = useLocale();
  const qs = scorecardQuery(query);
  const delivery = useStorePoll(
    `scorecard-delivery${qs}`,
    async (signal) => fetchDeliveryScorecard(query, signal),
    POLL_MS,
    { initial: () => peekApi(`/api/scorecard/delivery${qs}`, normalizeDeliveryScorecard) },
  );
  if (!delivery.data) {
    return (
      <NoticeBanner tone={delivery.error ? "fail" : "idle"} role={delivery.error ? "alert" : "status"}>
        {delivery.error
          ? `${t("交付与守恒报告加载失败：", "Could not load delivery conservation report: ")}${delivery.error}`
          : t("正在加载交付与守恒报告…", "Loading delivery conservation report…")}
      </NoticeBanner>
    );
  }
  return <DeliveryConservationBody report={delivery.data} />;
}
