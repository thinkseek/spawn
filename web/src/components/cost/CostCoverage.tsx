import type { CoverageRowView, CoverageView } from "../../cost.ts";
import { cx, tr, useLocale } from "../ui";
import { Card, CardHeader } from "../aui/kit";

/** The coverage mark's colour: recorded use reads plainly; unpriced or
 * missing use is a warning a reader must not read as zero. */
function statusClass(row: CoverageRowView): string {
  return row.status === "collected" ? "text-foreground" : "text-warning";
}

/** One job: what it ran, whether its use was recorded, the in-plan tokens,
 * the price table's estimate and the actual paid amount (unknown without a
 * receipt), then why it has no usage, its unpriced tokens and a model
 * mismatch when the reported model is not the requested one. */
function CoverageRow({ row }: { row: CoverageRowView }) {
  const { locale } = useLocale();
  return (
    <li data-coverage-row data-coverage-status={row.status} className="min-w-0 border-t border-surface-border py-1.5">
      <div className="flex min-w-0 items-baseline gap-2 text-caption">
        <span className="shrink-0 font-mono text-muted-foreground" title={row.execution}>
          {row.key}
        </span>
        <span className="min-w-0 flex-1 truncate text-micro text-faint-foreground">
          {row.node ? `${row.node}${row.nodeVersion ? ` · ${row.nodeVersion}` : ""}` : row.job}
          {row.engine ? ` · ${row.engine}` : ""}
        </span>
        <span className="shrink-0 text-micro text-faint-foreground">{row.outcomeText}</span>
      </div>
      <div className="mt-0.5 grid grid-cols-4 gap-2 text-micro">
        <span data-coverage-status-text className={cx("min-w-0 truncate font-medium", statusClass(row))}>
          {row.statusText}
        </span>
        <span title={tr(locale, "该执行上报的 token 用量", "The tokens this execution reported")} className="tnum min-w-0 truncate text-foreground">
          {row.usageText}
        </span>
        <span title={tr(locale, "按价表估算的已定价金额；未定价的用量不计入，从不按零计", "The price table's estimate of the priced use; unpriced use is not folded in, never zero")} className={cx("tnum min-w-0 truncate", statusClass(row))}>
          {row.estimateText}
        </span>
        <span title={tr(locale, "未读取供应商回执，实付金额未知，不能按零计", "No provider receipt is read: the actual amount paid is unknown, never zero")} className="tnum min-w-0 truncate text-warning">
          {row.paidText}
        </span>
      </div>
      {(row.reasonText || row.unpricedText || row.mismatchText || row.attempts > 1) && (
        <div className="mt-0.5 flex min-w-0 flex-wrap items-baseline gap-x-2 gap-y-0.5 text-micro">
          {row.reasonText && <span className="break-words text-warning">{row.reasonText}</span>}
          {row.unpricedText && <span className="break-words text-warning">{row.unpricedText}</span>}
          {row.mismatchText && <span className="break-words text-warning">{row.mismatchText}</span>}
          {row.attempts > 1 && (
            <span className="text-faint-foreground">
              {tr(locale, `第 ${row.attempts} 次尝试`, `attempt ${row.attempts}`)}
            </span>
          )}
        </div>
      )}
    </li>
  );
}

/**
 * The window's per-execution usage coverage (GitHub #728): of the remote
 * agent jobs that finished in it, how many have usage, how many are
 * unpriced, how many none was provided for and how many failed to collect,
 * then each job's row. A job counted by no price reads "unpriced"; a job
 * with no usage reads "—", never "$0.00". The actual paid amount is unknown
 * because no provider receipt is read.
 */
export function CostCoverage({ view }: { view: CoverageView }) {
  const { locale } = useLocale();
  return (
    <Card as="section" aria-label={tr(locale, "每次执行的用量覆盖", "Usage coverage per execution")}>
      <CardHeader
        titleAs="h2"
        title={tr(locale, "每次执行的用量覆盖", "Usage coverage per execution")}
        description={tr(
          locale,
          "本窗口完成的远端 Agent 执行，按执行 ID 关联现有账目",
          "The remote agent executions that finished this window, joined to the cost record by execution id",
        )}
      />
      <div className="px-4 pb-2">
        {view.total === 0 ? (
          <p className="text-caption text-faint-foreground">
            {tr(locale, "本窗口无远端 Agent 执行。", "No remote agent execution in this window.")}
          </p>
        ) : (
          <>
            <div className="flex min-w-0 flex-wrap items-baseline gap-x-3 gap-y-1 text-caption">
              <span data-coverage-headline className="font-medium text-foreground">
                {view.headline}
              </span>
              <span data-coverage-detail className="text-muted-foreground">
                {view.detail}
              </span>
            </div>
            <p data-coverage-outcomes className="mt-0.5 text-micro text-faint-foreground">
              {view.outcomes}
            </p>
            <div className="mt-1 grid grid-cols-4 gap-2 text-micro uppercase tracking-[0.06em] text-faint-foreground">
              <span>{view.columns.status}</span>
              <span>{view.columns.usage}</span>
              <span>{view.columns.estimate}</span>
              <span>{view.columns.paid}</span>
            </div>
            <ul>
              {view.rows.map((row) => (
                <CoverageRow key={`${row.key}:${row.execution}`} row={row} />
              ))}
            </ul>
            {view.truncated && (
              <p data-coverage-truncated className="pt-1 text-micro text-faint-foreground">
                {tr(
                  locale,
                  `显示前 ${view.shown} 条；其余按汇总计数。`,
                  `Showing the first ${view.shown}; the rest are in the totals.`,
                )}
              </p>
            )}
            <p data-coverage-paid-note className="pt-1 text-micro text-faint-foreground">
              {view.paidNote}
            </p>
          </>
        )}
      </div>
    </Card>
  );
}
