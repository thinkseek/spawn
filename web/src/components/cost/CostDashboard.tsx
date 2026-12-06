import type { BudgetGauge, Dashboard, RankBar, Tile, TrendBar } from "../../cost.ts";
import { unpricedWord } from "../../cost.ts";
import { cx, tr, useLocale } from "../ui";
import { Card, CardHeader } from "../aui/kit";
// CostView imports this file too; UnpricedMark is only called at render,
// so the cycle never reads it before CostView has defined it.
import { UnpricedMark } from "./CostView";

/** A small uppercase heading inside a card. */
function Caption({ children }: { children: string }) {
  return (
    <div className="text-micro font-medium uppercase tracking-[0.08em] text-faint-foreground">{children}</div>
  );
}

function TileView({ name, tile }: { name: string; tile: Tile }) {
  return (
    <div title={tile.title} className="min-w-0 px-2 py-2">
      <Caption>{name}</Caption>
      <div className="tnum mt-1 truncate text-[1.375rem] font-semibold leading-tight text-foreground">
        {tile.value}
      </div>
      <div className="tnum mt-1 min-w-0 break-words text-micro text-muted-foreground">{tile.detail}</div>
    </div>
  );
}

/** The four tiles in one card: four across, two across when narrow. */
function Tiles({ view }: { view: Dashboard }) {
  const { locale } = useLocale();
  return (
    <Card as="section" aria-label={tr(locale, "费用概览", "Cost at a glance")}>
      <div data-cost-tiles className="grid grid-cols-2 gap-y-1 px-2 py-1 lg:grid-cols-4 [&>*]:min-w-0">
        <TileView name={tr(locale, "支出", "Spend")} tile={view.spend} />
        <TileView name="Token" tile={view.tokens} />
        <TileView name={tr(locale, "缓存命中率", "Cache-read share")} tile={view.cache} />
        <TileView name={tr(locale, "每次落地成本", "Per landed task")} tile={view.landing} />
      </div>
    </Card>
  );
}

/** The spend by step as a row of bars; a step with use on no price gets a
 * warning cap, so it never reads as a step that cost nothing. */
function Trend({ bars, note, unpriced }: { bars: TrendBar[]; note: string; unpriced: number }) {
  const { locale } = useLocale();
  const ticks = new Set([0, Math.floor((bars.length - 1) / 2), bars.length - 1]);
  const allZero = bars.every((bar) => bar.height === 0);
  return (
    <Card as="section" className="min-w-0">
      <CardHeader titleAs="h2" title={tr(locale, "支出趋势", "Spend over the window")} description={note} />
      <div className="px-4 pb-3">
        {bars.length === 0 ? (
          <p className="text-caption text-faint-foreground">{tr(locale, "暂无趋势数据。", "No trend in this answer.")}</p>
        ) : (
          <>
            <div data-cost-trend className={cx("flex h-24 items-end gap-0.5", allZero && "border-b border-surface-border")} role="img" aria-label={`${tr(locale, "支出", "Spend")}, ${note}`}>
              {bars.map((bar, index) => (
                <div key={index} title={bar.title} className="flex h-full min-w-0 flex-1 flex-col justify-end">
                  {bar.unpriced && (
                    <div data-cost-unpriced-step className="mb-px h-1 rounded-sm bg-warning" />
                  )}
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
                {tr(locale, "含未定价用量的时段", "step with unpriced use")}
              </p>
            )}
          </>
        )}
      </div>
    </Card>
  );
}

function Gauge({ gauge }: { gauge: BudgetGauge }) {
  const { locale } = useLocale();
  return (
    <li data-cost-budget className="min-w-0 py-1.5 text-caption">
      <div className="flex min-w-0 items-baseline gap-2">
        <span className="shrink-0 font-mono text-muted-foreground">{gauge.key}</span>
        {gauge.label && <span className="min-w-0 flex-1 truncate text-foreground">{gauge.label}</span>}
        <span className={cx("tnum ml-auto shrink-0", gauge.over ? "font-medium text-warning" : "text-foreground")}>
          {gauge.percent}
        </span>
      </div>
      <div className="mt-1 h-1.5 overflow-hidden rounded-full bg-muted">
        <div
          className={cx("h-full rounded-full", gauge.over ? "bg-warning" : "bg-info")}
          style={{ width: `${gauge.width}%` }}
        />
      </div>
      <div
        className={cx("tnum mt-0.5 text-micro", gauge.over ? "text-warning" : "text-faint-foreground")}
        title={gauge.over ? tr(locale, "已达或超过日预算：今日 cost_budget 告警已打开", "At or past its daily budget: the cost_budget alert is open for today") : undefined}
      >
        {gauge.text}
        {gauge.over ? tr(locale, " · 已达预算", " · budget reached") : ""}
      </div>
    </li>
  );
}

function Budgets({ gauges }: { gauges: BudgetGauge[] }) {
  const { locale } = useLocale();
  return (
    <Card as="section" className="min-w-0">
      <CardHeader
        titleAs="h2"
        title={tr(locale, "日预算", "Daily budgets")}
        description={tr(locale, "各任务今日（UTC）已用", "each mission's spend of the UTC day so far")}
      />
      <ul className="px-4 pb-2">
        {gauges.map((gauge) => (
          <Gauge key={gauge.key} gauge={gauge} />
        ))}
      </ul>
    </Card>
  );
}

/** One ranked row: its id and name, its bar of the window's dollars, its
 * amount and share. A row of only unpriced use draws a dashed warning bar,
 * never an empty one. */
function Bar({ bar }: { bar: RankBar }) {
  const { locale } = useLocale();
  const onlyUnpriced = bar.usd === "unpriced";
  return (
    <li data-cost-bar className="min-w-0 py-1 text-caption">
      <div className="flex min-w-0 items-baseline gap-2">
        <span className={cx("font-mono text-muted-foreground", bar.label ? "shrink-0" : "min-w-0 truncate")} title={bar.key}>
          {bar.key}
        </span>
        {bar.label && (
          <span className="min-w-0 flex-1 truncate text-foreground" title={bar.label}>
            {bar.label}
          </span>
        )}
        <span className={cx("tnum ml-auto shrink-0", onlyUnpriced ? "text-warning" : "text-foreground")}>
          {onlyUnpriced ? unpricedWord(locale) : bar.usd}
        </span>
        {bar.share !== null && (
          <span className="tnum w-9 shrink-0 text-right text-micro text-faint-foreground">{bar.share}</span>
        )}
      </div>
      <div className="mt-1 flex items-center gap-2">
        <div className="h-1.5 min-w-0 flex-1 overflow-hidden rounded-full bg-muted">
          {onlyUnpriced ? (
            <div className="h-full w-full rounded-full border border-dashed border-warning bg-wait-tint" />
          ) : (
            <div className="h-full rounded-full bg-info" style={{ width: `${Math.max(bar.width, 0.5)}%` }} />
          )}
        </div>
        {bar.unpriced_short && (
          <span className="shrink-0 text-micro">
            <UnpricedMark text={bar.unpriced_text ?? bar.unpriced_short} label={bar.unpriced_short} />
          </span>
        )}
      </div>
    </li>
  );
}

function TopModels({ bars }: { bars: RankBar[] }) {
  const { locale } = useLocale();
  return (
    <Card as="section" className="min-w-0">
      <CardHeader
        titleAs="h2"
        title={tr(locale, "模型支出 Top 5", "Top models")}
        description={tr(locale, "占本窗口美元支出", "share of the window's dollars")}
      />
      {bars.length === 0 ? (
        <p className="px-4 pb-3 text-caption text-faint-foreground">{tr(locale, "本窗口无记录。", "None in this window.")}</p>
      ) : (
        <ul className="px-4 pb-2">
          {bars.map((bar) => (
            <Bar key={bar.key} bar={bar} />
          ))}
        </ul>
      )}
    </Card>
  );
}

/**
 * The cost page's dashboard for one window (GitHub #64), from `dashboard()`
 * (web/src/cost.ts) alone: the four tiles, then the trend beside the top
 * models and the daily budgets (only when a mission has one). The missions
 * are the page's breakdown's, not ranked again here.
 */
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
