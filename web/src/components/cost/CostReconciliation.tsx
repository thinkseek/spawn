import { ShieldCheck, TriangleAlert } from "lucide-react";

import type { ReconciliationView } from "../../cost.ts";
import { CAPS_LABEL, Card, CardHeader, cx, useLocale } from "../ui";

export function CostReconciliation({ view }: { view: ReconciliationView }) {
  const { t } = useLocale();
  const cols: Array<[string, string?]> = [
    [t("执行 / 任务", "Execution / Task"), "pr-3"],
    [t("请求模型", "Requested"), "pr-3"],
    [t("上报模型", "Reported"), "pr-3"],
    [t("核验模型", "Attested"), "pr-3"],
    [t("来源 / 缺失", "Source / Missing"), "pr-3"],
    [t("估算 / 实付", "Est / Actual"), "pr-3 text-right"],
    [t("标记", "Flags")],
  ];
  return (
    <Card className="min-w-0">
      <div data-cost-reconciliation>
        <CardHeader
          icon={<ShieldCheck size={14} />}
          title={t("模型核验与账单对账", "Model attestation & bill reconciliation")}
          meta={
            <span
              title={view.unreconciled_note ?? undefined}
              className={cx(
                "rounded px-1.5 py-0.5 text-micro font-medium",
                view.reconciled ? "bg-muted text-foreground" : "bg-wait-tint text-warning",
              )}
            >
              {view.status_label}
            </span>
          }
        />
        <div className="grid grid-cols-3 gap-2 border-b border-surface-border px-4 py-2 text-caption">
          {(
            [
              [t("估算支出", "Estimated"), view.estimated],
              [t("账单实付", "Actual paid"), view.actual],
              [t("差额", "Delta"), view.delta],
            ] as const
          ).map(([label, val]) => (
            <div key={label}>
              <div className="text-micro text-faint-foreground">{label}</div>
              <div className="tnum font-semibold text-foreground">{val}</div>
            </div>
          ))}
        </div>

        {view.documents.length > 0 && (
          <div className="border-b border-surface-border px-4 py-2 text-micro">
            <div className={cx("mb-1", CAPS_LABEL)}>{t("对账单据", "Bill documents")}</div>
            <ul className="space-y-1">
              {view.documents.map((doc) => (
                <li key={doc.key} className="flex flex-wrap items-baseline gap-x-3 gap-y-0.5">
                  <span className="font-mono text-foreground">{doc.source}/{doc.document_id}</span>
                  <span className="tnum text-muted-foreground">{doc.actual_amount}</span>
                  <span className="tnum text-foreground">{t("实付", "Actual")}: {doc.actual_usd}</span>
                  <span className="tnum text-muted-foreground">{t("差额", "Delta")}: {doc.delta_usd}</span>
                  <span className="tnum text-faint-foreground">{doc.period_label}</span>
                  <span className="tnum text-faint-foreground">{t("采集", "Ingested")}: {doc.ingested_label}</span>
                  <span className="text-faint-foreground">{doc.status_label}</span>
                </li>
              ))}
            </ul>
          </div>
        )}

        {view.executions.length > 0 && (
          <div className="overflow-x-auto px-4 py-2">
            <table className="w-full border-collapse text-left text-micro">
              <thead>
                <tr className="border-b border-surface-border text-faint-foreground">
                  {cols.map(([label, cls]) => (
                    <th key={label} className={cx("py-1 font-medium", cls)}>
                      {label}
                    </th>
                  ))}
                </tr>
              </thead>
              <tbody>
                {view.executions.map((row) => (
                  <tr key={row.execution} className="border-b border-surface-border/60 align-top">
                    <td className="py-1.5 pr-3 font-mono text-foreground">
                      {row.execution}
                      {row.task_id !== null && <span className="ml-1.5 text-faint-foreground">#{row.task_id}</span>}
                    </td>
                    <td className="py-1.5 pr-3 font-mono text-muted-foreground">{row.requested_model}</td>
                    <td className="py-1.5 pr-3 font-mono text-foreground">{row.reported_model}</td>
                    <td className="py-1.5 pr-3 font-mono text-muted-foreground">{row.attested_model}</td>
                    <td className="py-1.5 pr-3 text-muted-foreground">{row.missing_reason ?? row.usage_sources}</td>
                    <td className="tnum py-1.5 pr-3 text-right text-foreground">
                      {row.estimated_usd} / {row.allocated_actual_usd}
                    </td>
                    <td className="py-1.5">
                      <div className="flex flex-wrap gap-1">
                        {row.model_mismatch && (
                          <span className="inline-flex items-center gap-0.5 rounded bg-wait-tint px-1 py-px text-warning">
                            <TriangleAlert size={11} aria-hidden="true" />
                            {t("模型不一致（不计评级）", "mismatch (ungraded)")}
                          </span>
                        )}
                        {row.potential_duplicate_charge && (
                          <span
                            title={row.duplicate_charge_title}
                            className="rounded bg-wait-tint px-1 py-px text-warning"
                          >
                            {t("潜在重复扣费（未冲销）", "potential dup charge")}
                          </span>
                        )}
                      </div>
                    </td>
                  </tr>
                ))}
              </tbody>
            </table>
            {view.truncated_note && (
              <p className="mt-1.5 text-micro text-faint-foreground">{view.truncated_note}</p>
            )}
          </div>
        )}
      </div>
    </Card>
  );
}
