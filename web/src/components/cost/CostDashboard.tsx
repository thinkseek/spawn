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
        className="grid grid-cols-2 gap-4 lg:grid-cols-4 [&>*]:min-w-0"
      >
        {tiles.map(([name, tile]) => (
          <div key={name} title={tile.title} className="min-w-0">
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

function halfUsdLabel(peakLabel: string | null): string | null {
  if (!peakLabel) return null;
  const m = /^\$([0-9]+(?:\.[0-9]+)?)$/.exec(peakLabel.trim());
  if (!m) return null;
  const half = Number(m[1]) / 2;
  if (!Number.isFinite(half) || half <= 0) return null;
  const decimals = m[1].includes(".") ? m[1].split(".")[1]!.length : 0;
  return `$${half.toFixed(decimals)}`;
}

function Trend(p: { bars: TrendBar[]; peakLabel: string | null; note: string; unpriced: number }) {
  const { bars, peakLabel, note, unpriced } = p;
  const { t } = useLocale();
  const allZero = bars.every((bar) => bar.height === 0);
  const activeBuckets = bars.filter((bar) => bar.height > 0).length;
  const midLabel = halfUsdLabel(peakLabel);
  return (
    <Card as="section" className="h-full min-w-0">
      <CardHeader titleAs="h2" title={t("支出趋势", "Spend over the window")} description={note} />
      <div className="flex min-w-0 flex-1 flex-col">
        {bars.length === 0 ? (
          <p className="text-caption text-faint-foreground">{t("暂无趋势数据。", "No trend in this answer.")}</p>
        ) : (
          <>
            <div className="flex min-h-32 flex-1 items-stretch gap-2 sm:min-h-40">
              <div
                data-cost-trend
                className={cx("relative flex min-h-32 min-w-0 flex-1 items-end gap-0.5 sm:min-h-40", allZero && "border-b border-surface-border")}
                role="img"
                aria-label={`${t("支出", "Spend")}, ${note}`}
              >
                <div aria-hidden="true" className="pointer-events-none absolute inset-x-0 top-0 border-t border-surface-border/40" />
                <div aria-hidden="true" className="pointer-events-none absolute inset-x-0 top-1/2 border-t border-dashed border-surface-border/50" />
                <div aria-hidden="true" className="pointer-events-none absolute inset-x-0 bottom-0 border-b border-surface-border/70" />
                {bars.map((bar, index) => (
                  <div key={index} title={bar.title} className="relative z-10 flex h-full min-w-0 flex-1 flex-col justify-end">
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
              {peakLabel && (
                <div
                  aria-hidden="true"
                  className="tnum flex shrink-0 flex-col justify-between text-right text-micro leading-none text-faint-foreground"
                >
                  <span>{peakLabel}</span>
                  {midLabel && <span>{midLabel}</span>}
                  <span>$0</span>
                </div>
              )}
            </div>
            <div className="tnum mt-1 flex items-center justify-between gap-2 text-micro text-faint-foreground">
              {[0, Math.floor((bars.length - 1) / 2), bars.length - 1]
                .filter((i, pos, arr) => i >= 0 && arr.indexOf(i) === pos)
                .map((i) => (
                  <span key={i} className="whitespace-nowrap">
                    {bars[i]?.label ?? ""}
                  </span>
                ))}
            </div>
            {(peakLabel || activeBuckets > 0) && (
              <div className="tnum mt-3 flex flex-wrap items-center gap-x-4 gap-y-1 border-t border-surface-border pt-2.5 text-micro text-muted-foreground">
                {peakLabel && (
                  <span>
                    {t("单时段峰值", "Peak bucket")} <strong className="font-semibold text-foreground">{peakLabel}</strong>
                  </span>
                )}
                <span>
                  {t(`活跃时段 ${activeBuckets}/${bars.length}`, `${activeBuckets}/${bars.length} active buckets`)}
                </span>
              </div>
            )}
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
      <ul className="min-w-0">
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
        <p className="text-caption text-faint-foreground">
          {t("本窗口无记录。", "None in this window.")}
        </p>
      ) : (
        <ul className="min-w-0">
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
      <div className="grid grid-cols-1 gap-4 lg:grid-cols-[3fr_2fr] [&>*]:min-w-0">
        <Trend
          bars={view.trend}
          peakLabel={view.trend_peak_label}
          note={view.trend_note}
          unpriced={view.trend_unpriced}
        />
        <div className="flex min-w-0 flex-col gap-4">
          <TopModels bars={view.models} />
          {view.budgets.length > 0 && <Budgets gauges={view.budgets} />}
        </div>
      </div>
    </div>
  );
}
