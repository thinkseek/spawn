import type { CoverageRowView, CoverageView } from "../../cost.ts";
import { CAPS_LABEL, cx, useLocale } from "../ui";
import { Card, CardHeader } from "../aui/kit";

const statusClass = (row: CoverageRowView) =>
  row.status === "collected" ? "text-foreground" : "text-warning";

function CoverageRow({ row, colLabels }: { row: CoverageRowView; colLabels: readonly string[] }) {
  const { t } = useLocale();
  const warnings = [row.reasonText, row.unpricedText, row.mismatchText].filter(Boolean);
  const cells: Array<{ text: string; cls: string; title?: string; isStatus?: boolean }> = [
    { text: row.statusText, cls: cx("font-medium", statusClass(row)), isStatus: true },
    {
      text: row.usageText,
      cls: "tnum text-foreground",
      title: t("该执行上报的 token 用量", "The tokens this execution reported"),
    },
    {
      text: row.estimateText,
      cls: cx("tnum", statusClass(row)),
      title: t(
        "按价表估算的已定价金额；未定价的用量不计入，从不按零计",
        "The price table's estimate of the priced use; unpriced use is not folded in, never zero",
      ),
    },
    {
      text: row.paidText,
      cls: "tnum text-warning",
      title: t(
        "未读取供应商回执，实付金额未知，不能按零计",
        "No provider receipt is read: the actual amount paid is unknown, never zero",
      ),
    },
  ];
  return (
    <li data-coverage-row data-coverage-status={row.status} className="min-w-0 border-t border-surface-border py-1.5">
      <div className="flex min-w-0 items-baseline gap-2 text-caption">
        <span className="max-w-[16rem] truncate font-mono text-muted-foreground" title={row.execution}>{row.key}</span>
        <span className="min-w-0 flex-1 truncate text-micro text-faint-foreground">
          {[
            row.node ? `${row.node}${row.nodeVersion ? ` · ${row.nodeVersion}` : ""}` : row.job !== row.key ? row.job : null,
            row.engine,
          ]
            .filter(Boolean)
            .join(" · ")}
        </span>
        <span className="shrink-0 text-micro text-faint-foreground">{row.outcomeText}</span>
      </div>
      <div className="mt-0.5 grid grid-cols-2 gap-x-3 gap-y-1 text-micro sm:grid-cols-4 sm:gap-2">
        {cells.map((c, i) => (
          <span
            key={i}
            data-coverage-status-text={c.isStatus ? "" : undefined}
            title={c.title}
            className={cx("min-w-0 truncate", c.cls)}
          >
            <span className="mr-1 text-faint-foreground sm:hidden">{colLabels[i]}:</span>
            {c.text}
          </span>
        ))}
      </div>
      {(warnings.length > 0 || row.attempts > 1) && (
        <div className="mt-0.5 flex min-w-0 flex-wrap items-baseline gap-x-2 gap-y-0.5 text-micro">
          {warnings.map((w) => (
            <span key={w} className="break-words text-warning">{w}</span>
          ))}
          {row.attempts > 1 && (
            <span className="text-faint-foreground">{t(`第 ${row.attempts} 次尝试`, `attempt ${row.attempts}`)}</span>
          )}
        </div>
      )}
    </li>
  );
}

export function CostCoverage({ view }: { view: CoverageView }) {
  const { t } = useLocale();
  const cols = [view.columns.status, view.columns.usage, view.columns.estimate, view.columns.paid];
  if (view.total === 0) {
    return (
      <Card as="section" aria-label={t("每次执行的用量覆盖", "Usage coverage per execution")}>
        <div className="flex flex-wrap items-center justify-between gap-2 text-caption text-muted-foreground">
          <h2 className="font-medium text-foreground">
            {t("每次执行的用量覆盖", "Usage coverage per execution")}
          </h2>
          <span className="text-micro text-faint-foreground">
            {t("本窗口无远端 Agent 执行。", "No remote agent execution in this window.")}
          </span>
        </div>
      </Card>
    );
  }
  return (
    <Card as="section" aria-label={t("每次执行的用量覆盖", "Usage coverage per execution")}>
      <CardHeader
        titleAs="h2"
        title={t("每次执行的用量覆盖", "Usage coverage per execution")}
        description={t(
          "本窗口完成的远端 Agent 执行，按执行 ID 关联现有账目",
          "The remote agent executions that finished this window, joined to the cost record by execution id",
        )}
      />
      <div className="min-w-0">
        <div className="flex min-w-0 flex-wrap items-baseline gap-x-3 gap-y-1 text-caption">
          <span data-coverage-headline className="font-medium text-foreground">{view.headline}</span>
          <span data-coverage-detail className="text-muted-foreground">{view.detail}</span>
        </div>
        <p data-coverage-outcomes className="mt-0.5 text-micro text-faint-foreground">{view.outcomes}</p>
        <div className={cx("mt-1 hidden grid-cols-4 gap-2 sm:grid", CAPS_LABEL)}>
          {cols.map((c) => (
            <span key={c}>{c}</span>
          ))}
        </div>
        <ul>
          {view.rows.map((row) => (
            <CoverageRow key={`${row.key}:${row.execution}`} row={row} colLabels={cols} />
          ))}
        </ul>
        {view.truncated && (
          <p data-coverage-truncated className="pt-1 text-micro text-faint-foreground">
            {t(`显示前 ${view.shown} 条；其余按汇总计数。`, `Showing the first ${view.shown}; the rest are in the totals.`)}
          </p>
        )}
        <p data-coverage-paid-note className="pt-1 text-micro text-faint-foreground">{view.paidNote}</p>
      </div>
    </Card>
  );
}
