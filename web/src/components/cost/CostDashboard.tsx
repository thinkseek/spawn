import type { BudgetGauge, Dashboard, RankBar, TrendBar } from "../../cost.ts";
import { CAPS_LABEL, ProgressBar, cx, useLocale } from "../ui";
import { Card, CardHeader } from "../aui/kit";
import { CostRowHeader, UnpricedMark } from "./CostView";

function Tiles({ view }: { view: Dashboard }) {
  const { t } = useLocale();
  const tiles = [
    [t("支出", "Spend"), view.spend],
    ["Token", view.tokens],
    [t("缓存命中率", "Cache-read share"), view.cache],
    [t("每次落地成本", "Per landed task"), view.landing],
  ] as const;
  return (
    <Card as="section" aria-label={t("费用概览", "Cost at a glance")}>
      <div
        data-cost-tiles
        className="grid grid-cols-2 gap-y-1 px-2 py-1 lg:grid-cols-4 [&>*]:min-w-0"
      >
        {tiles.map(([name, tile]) => (
          <div key={name} title={tile.title} className="min-w-0 px-2 py-2">
            <div className={CAPS_LABEL}>{name}</div>
            <div className="tnum mt-1 truncate text-[1.375rem] font-semibold leading-tight text-foreground">
              {tile.value}
            </div>
            <div className="tnum mt-1 min-w-0 break-words text-micro text-muted-foreground">
              {tile.detail}
            </div>
          </div>
        ))}
      </div>
    </Card>
  );
}

function Trend(p: { bars: TrendBar[]; note: string; unpriced: number }) {
  const { bars, note, unpriced } = p;
  const { t } = useLocale();
  const ticks = new Set([0, Math.floor((bars.length - 1) / 2), bars.length - 1]);
  const allZero = bars.every((bar) => bar.height === 0);
  return (
    <Card as="section" className="min-w-0">
      <CardHeader titleAs="h2" title={t("支出趋势", "Spend over the window")} description={note} />
      <div className="px-4 pb-3">
        {bars.length === 0 ? (
          <p className="text-caption text-faint-foreground">{t("暂无趋势数据。", "No trend in this answer.")}</p>
        ) : (
          <>
            <div
              data-cost-trend
              className={cx("flex h-24 items-end gap-0.5", allZero && "border-b border-surface-border")}
              role="img"
              aria-label={`${t("支出", "Spend")}, ${note}`}
            >
              {bars.map((bar, index) => (
                <div key={index} title={bar.title} className="flex h-full min-w-0 flex-1 flex-col justify-end">
                  {bar.unpriced && <div data-cost-unpriced-step className="mb-px h-1 rounded-sm bg-warning" />}
                  {!allZero && (
                    <div
                      className={cx("rounded-t-sm", bar.height > 0 ? "bg-info" : "bg-surface-border")}
                      style={{ height: bar.height > 0 ? `${bar.height}%` : "1px" }}
                    />
                  )}
                </div>
              ))}
            </div>
            <div className="mt-1 flex gap-0.5 text-micro text-faint-foreground">
              {bars.map((bar, index) => (
                <span key={index} className="tnum min-w-0 flex-1 overflow-visible whitespace-nowrap text-center">
                  {ticks.has(index) ? bar.label : ""}
                </span>
              ))}
            </div>
            {unpriced > 0 && (
              <p className="mt-2 flex items-center gap-1.5 text-micro text-faint-foreground">
                <span aria-hidden="true" className="inline-block h-1 w-3 rounded-sm bg-warning" />
                {t("含未定价用量的时段", "step with unpriced use")}
              </p>
            )}
          </>
        )}
      </div>
    </Card>
  );
}

function Budgets({ gauges }: { gauges: BudgetGauge[] }) {
  const { t } = useLocale();
  return (
    <Card as="section" className="min-w-0">
      <CardHeader
        titleAs="h2"
        title={t("日预算", "Daily budgets")}
        description={t("各任务今日（UTC）已用", "each mission's spend of the UTC day so far")}
      />
      <ul className="px-4 pb-2">
        {gauges.map((g) => (
          <li key={g.key} data-cost-budget className="min-w-0 py-1.5 text-caption">
            <div className="flex min-w-0 items-baseline gap-2">
              <span className="shrink-0 font-mono text-muted-foreground">{g.key}</span>
              {g.label && <span className="min-w-0 flex-1 truncate text-foreground">{g.label}</span>}
              <span
                className={cx(
                  "tnum ml-auto shrink-0",
                  g.over ? "font-medium text-warning" : "text-foreground",
                )}
              >
                {g.percent}
              </span>
            </div>
            <ProgressBar
              pct={g.width}
              fillClass={g.over ? "bg-warning" : "bg-info"}
              trackClass="mt-1 h-1.5 bg-muted"
            />
            <div
              className={cx("tnum mt-0.5 text-micro", g.over ? "text-warning" : "text-faint-foreground")}
              title={
                g.over
                  ? t(
                      "已达或超过日预算：今日 cost_budget 告警已打开",
                      "At or past its daily budget: the cost_budget alert is open for today",
                    )
                  : undefined
              }
            >
              {g.text}
              {g.over ? t(" · 已达预算", " · budget reached") : ""}
            </div>
          </li>
        ))}
      </ul>
    </Card>
  );
}

function TopModels({ bars }: { bars: RankBar[] }) {
  const { locale, t } = useLocale();
  return (
    <Card as="section" className="min-w-0">
      <CardHeader
        titleAs="h2"
        title={t("模型支出 Top 5", "Top models")}
        description={t("占本窗口美元支出", "share of the window's dollars")}
      />
      {bars.length === 0 ? (
        <p className="px-4 pb-3 text-caption text-faint-foreground">
          {t("本窗口无记录。", "None in this window.")}
        </p>
      ) : (
        <ul className="px-4 pb-2">
          {bars.map((bar) => {
            const onlyUnpriced = bar.usd === "unpriced";
            return (
              <li key={bar.key} data-cost-bar className="min-w-0 py-1 text-caption">
                <CostRowHeader
                  keyText={bar.key}
                  label={bar.label}
                  usd={bar.usd}
                  share={bar.share}
                  locale={locale}
                />
                <div className="mt-1 flex items-center gap-2">
                  {onlyUnpriced ? (
                    <div className="h-1.5 min-w-0 flex-1 overflow-hidden rounded-full bg-muted">
                      <div className="h-full w-full rounded-full border border-dashed border-warning bg-wait-tint" />
                    </div>
                  ) : (
                    <ProgressBar
                      pct={Math.max(bar.width, 0.5)}
                      fillClass="bg-info"
                      trackClass="h-1.5 flex-1 bg-muted"
                    />
                  )}
                  {bar.unpriced_short && (
                    <span className="shrink-0 text-micro">
                      <UnpricedMark
                        text={bar.unpriced_text ?? bar.unpriced_short}
                        label={bar.unpriced_short}
                      />
                    </span>
                  )}
                </div>
              </li>
            );
          })}
        </ul>
      )}
    </Card>
  );
}

export function CostDashboard({ view }: { view: Dashboard }) {
  return (
    <div className="flex flex-col gap-4">
      <Tiles view={view} />
      <div className="grid grid-cols-1 items-start gap-4 lg:grid-cols-[3fr_2fr] [&>*]:min-w-0">
        <Trend bars={view.trend} note={view.trend_note} unpriced={view.trend_unpriced} />
        <div className="flex min-w-0 flex-col gap-4">
          <TopModels bars={view.models} />
          {view.budgets.length > 0 && <Budgets gauges={view.budgets} />}
        </div>
      </div>
    </div>
  );
}
