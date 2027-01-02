import { useEffect, useState } from "react";
import { CircleDollarSign, TriangleAlert, X } from "lucide-react";

import { useStorePoll } from "../../storePoll";
import {
  billingTierBadgeLabel, billingTiersSummary, compactCount, costRowHref, costTabFromHash, costView, coverageView, dashboard, fetchCost, formatTokens, formatUsd, nodeUsageStatusLabel, peekCost, reconciliationView, rowLines, sortNodeUsageModels,
  unpricedNoteTitle, unpricedShort, unpricedWord, type CostTab, type CostView as Figures, type Fold, type ModelTier, type Row,
} from "../../cost.ts";
import {
  CAPS_LABEL, Card, CardHeader, FOCUS_RING, LiveStatus, NoticeBanner, PageShell, cx, useLocale,
} from "../ui";
import { Badge } from "../ui/badge";
import { Loading, Skeleton } from "../ui/skeleton";
import { CostCoverage } from "./CostCoverage";
import { CostDashboard } from "./CostDashboard";
import { CostReconciliation } from "./CostReconciliation";
import { CostRoiPanel } from "./CostRoiPanel";
import { SegmentedControl } from "../aui/kit";

const POLL_MS = 30_000;
const WINDOWS = ["24h", "7d"] as const;
type WindowId = (typeof WINDOWS)[number];

export async function warmCost(): Promise<void> {
  await fetchCost("24h", null, new AbortController().signal);
}

export function UnpricedMark({ text, label = text }: { text: string; label?: string }) {
  const { t } = useLocale();
  return (
    <span
      data-cost-unpriced
      title={t(
        `${text}：这些 token 所用模型未在 SPAWN_MODEL_PRICES 中定价，只计数、不计费`,
        `${text}: these tokens ran on a model SPAWN_MODEL_PRICES does not price; they are counted, their cost is not`,
      )}
      className="min-w-0 break-words rounded bg-wait-tint px-1 py-px font-medium text-warning"
    >
      {label}
    </span>
  );
}

export function CostRowHeader(p: {
  keyText: string;
  label: string | null;
  usd: string;
  share: string | null;
  locale: "zh" | "en";
  shareTitle?: string;
}) {
  return (
    <div className="flex min-w-0 items-baseline gap-2">
      <span
        className={cx("font-mono text-muted-foreground", p.label ? "shrink-0" : "min-w-0 truncate")}
        title={p.keyText}
      >
        {p.keyText}
      </span>
      {p.label && (
        <span className="min-w-0 flex-1 truncate text-foreground" title={p.label}>
          {p.label}
        </span>
      )}
      <span
        className={cx(
          "tnum ml-auto shrink-0 whitespace-nowrap",
          p.usd === "unpriced" ? "text-warning" : "text-foreground",
        )}
      >
        {p.usd === "unpriced" ? unpricedWord(p.locale) : p.usd}
      </span>
      {p.share !== null && (
        <span title={p.shareTitle} className="tnum w-9 shrink-0 text-right text-micro text-faint-foreground">
          {p.share}
        </span>
      )}
    </div>
  );
}

const LISTS = { Missions: "任务", Tasks: "子任务", Agents: "Agent" } as const;

function Rows(p: { title: keyof typeof LISTS; rows: Row[]; more?: Fold | null }) {
  const { title, rows, more = null } = p;
  const { locale, t } = useLocale();
  return (
    <div className="min-w-0">
      <div className={cx("px-4 pt-3 pb-1", CAPS_LABEL)}>{t(LISTS[title], title)}</div>
      {rows.length === 0 ? (
        <p className="px-4 pb-2 text-caption text-faint-foreground">
          {t("本窗口无记录。", "None in this window.")}
        </p>
      ) : (
        <ul className="pb-2">
          {rows.map((row) => {
            const { first, second } = rowLines(row);
            return (
              <li key={first.key} className="min-w-0 text-caption">
                <a
                  href={costRowHref(title, row)}
                  data-cost-row-link
                  className="block min-w-0 px-4 py-1 transition-colors hover:bg-surface-hover focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-ring"
                >
                  <CostRowHeader
                    keyText={first.key}
                    label={first.label}
                    usd={first.usd}
                    share={first.share}
                    locale={locale}
                    shareTitle={t("占本窗口美元支出的比例", "Its share of this window's dollars")}
                  />
                  {second.length > 0 && (
                    <div className="mt-0.5 flex min-w-0 flex-wrap items-baseline gap-x-2 gap-y-0.5 text-micro">
                      {second.map((text, index) =>
                        index === 0 && row.unpriced_text ? (
                          <UnpricedMark key={text} text={text} label={row.unpriced_short ?? text} />
                        ) : (
                          <span
                            key={text}
                            title={t(
                              "该任务已定价美元 ÷ 其在窗口内落地或被验收的子任务数",
                              "This mission's priced dollars over its tasks that landed or were accepted in the window",
                            )}
                            className="tnum min-w-0 break-words text-faint-foreground"
                          >
                            {text}
                          </span>
                        ),
                      )}
                    </div>
                  )}
                </a>
              </li>
            );
          })}
          {more && (
            <li
              data-cost-fold
              title={t(
                "前十名之外的其余条目，合并为一行",
                "The rest of this window's rows, past the ten costliest, folded into one line",
              )}
              className="tnum px-4 py-1 text-caption text-muted-foreground"
            >
              {more.text}
            </li>
          )}
        </ul>
      )}
    </div>
  );
}

function Notice({ figures }: { figures: Figures }) {
  if (!figures.unpriced_note && !figures.since) return null;
  return (
    <div data-cost-notice role="note">
      <NoticeBanner tone="warn" icon={<TriangleAlert size={14} aria-hidden="true" />}>
        <div className="space-y-0.5 break-words">
          {figures.unpriced_note && (
            <p title={unpricedNoteTitle(figures)}>
              {figures.unpriced_note_compact ?? figures.unpriced_note}
            </p>
          )}
          {figures.since && <p>{figures.since}</p>}
        </div>
      </NoticeBanner>
    </div>
  );
}

export function CostView(p: { initialMissionId?: number | null; onNavigateHash?: (hash: string) => void } = {}) {
  const { initialMissionId = null, onNavigateHash } = p;
  const { locale, t } = useLocale();
  const [picked, setPicked] = useState<WindowId>("24h");
  const [tab, setTab] = useState<CostTab>(() =>
    typeof window !== "undefined" ? costTabFromHash(window.location.hash) : "overview",
  );
  const [tierFilter, setTierFilter] = useState<"all" | ModelTier>("all");
  const [missionId, setMissionId] = useState<number | null>(initialMissionId);
  useEffect(() => {
    setMissionId(initialMissionId);
  }, [initialMissionId]);
  useEffect(() => {
    if (typeof window === "undefined") return;
    const sync = () => setTab(costTabFromHash(window.location.hash));
    window.addEventListener("hashchange", sync);
    return () => window.removeEventListener("hashchange", sync);
  }, []);
  const switchTab = (next: CostTab) => {
    setTab(next);
    const target = next === "roi" ? "#/cost?tab=roi" : missionId !== null ? `#/cost?mission=${missionId}` : "#/cost";
    if (onNavigateHash) onNavigateHash(target);
    else if (typeof window !== "undefined") window.location.hash = target;
  };
  const pollKey = missionId !== null ? `cost-${picked}-m${missionId}` : `cost-${picked}`;
  const poll = useStorePoll(pollKey, (signal) => fetchCost(picked, missionId, signal), POLL_MS, {
    initial: () => peekCost(picked, missionId),
  });
  const clearMissionFilter = () => {
    setMissionId(null);
    if (onNavigateHash) onNavigateHash("#/cost");
    else if (typeof window !== "undefined") window.location.hash = "#/cost";
  };
  const windowOptions = WINDOWS.map((id) => ({
    value: id,
    label: id === "24h" ? t("近 24 小时", "Last 24 h") : t("近 7 天", "Last 7 days"),
  }));
  const label = windowOptions.find((w) => w.value === picked)?.label ?? picked;
  const data =
    poll.data && poll.data.window === picked && (poll.data.mission ?? null) === missionId
      ? poll.data
      : null;
  const figures = data ? costView(data, locale) : null;
  const recon = data ? reconciliationView(data, locale) : null;
  const activeMissionName =
    missionId !== null ? (data?.missions.find((e) => e.mission === missionId)?.name ?? null) : null;

  return (
    <PageShell
      repeatsNav
      title={<h1 className="line-clamp-1 break-words text-title font-semibold tracking-tight text-foreground">{t("费用统计", "Cost")}</h1>}
      actions={
        <>
          {missionId !== null && (
            <span
              data-testid="cost-mission-filter"
              className="inline-flex h-7 items-center gap-1.5 rounded-chip bg-info-tint px-2.5 text-caption font-medium text-info"
            >
              <span className="max-w-48 truncate">
                {activeMissionName
                  ? t(
                      `项目 #${missionId} · ${activeMissionName}`,
                      `Project #${missionId} · ${activeMissionName}`,
                    )
                  : t(`项目 #${missionId}`, `Project #${missionId}`)}
              </span>
              <button
                type="button"
                data-testid="cost-clear-mission"
                onClick={clearMissionFilter}
                aria-label={t("清除项目筛选", "Clear project filter")}
                className={cx(
                  "sp-touch-hit inline-flex size-4 items-center justify-center rounded-full hover:bg-info/15 pointer-coarse:size-6",
                  FOCUS_RING,
                )}
              >
                <X size={11} aria-hidden="true" />
              </button>
            </span>
          )}
          <SegmentedControl
            size="sm"
            aria-label={t("费用视图标签", "Cost section tab")}
            value={tab}
            onChange={(value) => switchTab(value)}
            options={[
              { value: "overview" as const, label: t("账本总览", "Overview") },
              { value: "roi" as const, label: t("ROI 分析", "ROI Analysis") },
            ]}
          />
          <SegmentedControl
            size="sm"
            aria-label={t("费用时间窗", "Cost window")}
            value={picked}
            onChange={(value) => setPicked(value)}
            options={windowOptions}
          />
          <LiveStatus error={poll.error} label={t("已同步", "Live")} />
        </>
      }
      bodyClassName="p-4 sm:p-5"
    >
      {data && figures ? (
        tab === "roi" ? (
          <div className="mx-auto flex max-w-[1440px] flex-col gap-4">
            <CostRoiPanel
              snapshot={data.roi_analysis ?? null}
              windowId={picked}
              costData={data}
              fleetTokens={data.node_usage ? data.node_usage.total.tokens.input + data.node_usage.total.tokens.output + data.node_usage.total.tokens.cache_write + data.node_usage.total.tokens.cache_read : 0}
              fleetNodes={data.node_usage?.by_node.length ?? 0}
              onOpenOverview={() => switchTab("overview")}
              onSelectMission={(id) => {
                setMissionId(id);
                setTab("overview");
                const target = `#/cost?mission=${id}`;
                if (onNavigateHash) onNavigateHash(target);
                else if (typeof window !== "undefined") window.location.hash = target;
              }}
            />
          </div>
        ) : (
        <div className="mx-auto flex max-w-[1440px] flex-col gap-4">
          {data.roi_analysis && (() => {
            const wRoi = picked === "24h" ? data.roi_analysis.window_24h : data.roi_analysis.window_7d;
            return (
            <div data-testid="cost-roi-callout" className="flex min-w-0 flex-wrap items-center gap-x-2.5 gap-y-1.5 rounded-card border border-surface-border bg-surface px-3.5 py-2 shadow-hairline">
              <Badge tone={wRoi.health.kind === "Healthy" ? "success" : wRoi.health.kind === "Watch" ? "warning" : "danger"} className="shrink-0">
                {t("ROI 常驻分析", "ROI")}
              </Badge>
              <span className="order-last w-full line-clamp-2 text-caption text-muted-foreground sm:order-none sm:w-auto sm:min-w-0 sm:flex-1 sm:truncate" title={wRoi.summary}>{wRoi.summary}</span>
              <button type="button" onClick={() => switchTab("roi")} className={cx("sp-touch-hit ml-auto inline-flex h-6 shrink-0 items-center rounded-control px-1 text-caption font-medium text-accent-ink hover:underline pointer-coarse:h-7 sm:ml-0", FOCUS_RING)}>
                {t("查看深度拆解 →", "Open ROI tab →")}
              </button>
            </div>
            );
          })()}
          <Notice figures={figures} />
          <CostDashboard view={dashboard(data, locale)} />
          {data.billing_tiers && (
            <Card className="min-w-0" data-testid="cost-billing-tiers">
              <CardHeader
                icon={<CircleDollarSign size={14} />}
                title={t("四态分账（现金 vs 零售等值 vs 免费 vs 外部）", "4-tier billing split")}
                meta={
                  <span className="tnum flex flex-wrap items-center gap-2 text-caption text-muted-foreground">
                    {missionId !== null && (
                      <span className="rounded bg-info-tint px-1.5 py-0.5 text-micro font-medium text-info">
                        {t("仅本项目", "Mission only")}
                      </span>
                    )}
                    <span>
                      {t("Owner 现金估算 ", "Owner cash est ")}
                      <strong className="text-foreground">{formatUsd(data.billing_tiers.owner_cash_estimated_usd)}</strong>
                    </span>
                  </span>
                }
              />
              <div className="grid grid-cols-1 gap-3 p-4 sm:grid-cols-2 lg:grid-cols-4">
                {billingTiersSummary(data.billing_tiers, locale).map((tier) => (
                  <div key={tier.id} className="min-w-0 rounded-control border border-surface-border bg-surface p-3">
                    <div className="truncate text-micro text-muted-foreground" title={tier.label}>{tier.label}</div>
                    <div className={cx("tnum mt-1 text-body font-semibold", tier.tone)}>{tier.amount}</div>
                    <div className="tnum mt-1 text-micro text-pretty text-faint-foreground">
                      {tier.tokens} tokens · {tier.note}
                    </div>
                  </div>
                ))}
              </div>
            </Card>
          )}
          {data.node_usage && (() => {
            const sortedModels = sortNodeUsageModels(data.node_usage.by_model);
            const tierCounts: Record<ModelTier, number> = { payg_api: 0, fixed_subscription: 0, internal_free: 0, external_key: 0 };
            for (const m of sortedModels) tierCounts[m.tier ?? "fixed_subscription"] += 1;
            const activeTier = tierFilter !== "all" && tierCounts[tierFilter] > 0 ? tierFilter : "all";
            const visibleModels = activeTier === "all"
              ? sortedModels
              : sortedModels.filter((m) => (m.tier ?? "fixed_subscription") === activeTier);
            const tierOptions = ([
              ["all", t(`全部 (${sortedModels.length})`, `All (${sortedModels.length})`)],
              ["payg_api", t(`按量 (${tierCounts.payg_api})`, `PAYG (${tierCounts.payg_api})`)],
              ["fixed_subscription", t(`订阅 (${tierCounts.fixed_subscription})`, `Sub (${tierCounts.fixed_subscription})`)],
              ["internal_free", t(`免费 (${tierCounts.internal_free})`, `Free (${tierCounts.internal_free})`)],
              ["external_key", t(`外部 (${tierCounts.external_key})`, `Ext (${tierCounts.external_key})`)],
            ] as const).filter(([id]) => id === "all" || tierCounts[id] > 0);
            const nodeTotalTok = data.node_usage.total.tokens.input + data.node_usage.total.tokens.output + data.node_usage.total.tokens.cache_write + data.node_usage.total.tokens.cache_read;
            const totalDeduped = data.node_usage.total.deduped_tokens ?? 0;
            return (
              <Card className="min-w-0" data-testid="cost-node-usage">
                <CardHeader
                  icon={<CircleDollarSign size={14} />}
                  title={`${t("节点本机用量覆盖", "Fleet node usage ingest")} · ${formatUsd(data.node_usage.total.usd)} · ${formatTokens(nodeTotalTok)} tok`}
                  meta={
                    <span className="tnum flex flex-wrap items-center gap-2 text-caption text-faint-foreground">
                      {totalDeduped > 0 && (
                        <span
                          data-testid="cost-node-deduped"
                          title={t(
                            `已从反向代理流量中剔除 ${formatTokens(totalDeduped)} 个与节点/远程重复计数的 token`,
                            `Deduped ${formatTokens(totalDeduped)} reverse-proxy tokens already covered by fleet/remote`,
                          )}
                          className="rounded bg-inset px-1.5 py-0.5 text-micro text-muted-foreground"
                        >
                          {t(`已去重 ${compactCount(totalDeduped)} tok`, `Deduped ${compactCount(totalDeduped)} tok`)}
                        </span>
                      )}
                      {data.node_usage.total.unpriced_tokens > 0 && (
                        <UnpricedMark
                          text={unpricedShort(data.node_usage.total.unpriced_tokens, locale) ?? ""}
                        />
                      )}
                      <span>
                        {t(
                          `${data.node_usage.by_node.length} 台活跃节点 · ${sortedModels.length} 个模型`,
                          `${data.node_usage.by_node.length} active nodes · ${sortedModels.length} models`,
                        )}
                      </span>
                    </span>
                  }
                />
                <div className="space-y-3 p-4">
                  {data.node_usage.by_node.length === 0 ? (
                    <p className="text-caption text-faint-foreground">{t("暂无节点用量上报。", "No node usage rows yet.")}</p>
                  ) : (
                    <div className="flex flex-wrap gap-2">
                      {data.node_usage.by_node.map((n) => {
                        const deduped = n.deduped_tokens ?? 0;
                        return (
                          <span
                            key={n.node}
                            data-node-status={n.status}
                            title={`${n.messages} msgs${n.sources.length ? ` · ${n.sources.join(", ")}` : ""}${deduped > 0 ? ` · ${t(`去重 ${formatTokens(deduped)}`, `deduped ${formatTokens(deduped)}`)}` : ""}`}
                            className={cx(
                              "tnum inline-flex items-center gap-1.5 rounded-chip border border-surface-border px-2.5 py-1 text-micro",
                              n.status === "reported"
                                ? "bg-success/10 text-success"
                                : n.status === "no_collector"
                                  ? "bg-inset text-muted-foreground"
                                  : "bg-wait-tint text-warning",
                            )}
                          >
                            <strong className="font-mono">{n.node}</strong>
                            <span>{nodeUsageStatusLabel(n.status, locale)}</span>
                            <span>· {formatTokens(n.tokens.input + n.tokens.output + n.tokens.cache_write + n.tokens.cache_read)}</span>
                            {deduped > 0 && (
                              <span className="text-muted-foreground">
                                · {t(`去重 ${compactCount(deduped)}`, `dedup ${compactCount(deduped)}`)}
                              </span>
                            )}
                          </span>
                        );
                      })}
                    </div>
                  )}
                  {sortedModels.length > 0 && (
                    <>
                      <div className="flex flex-wrap items-center gap-1.5" role="group" aria-label={t("按计费类别筛选", "Filter by billing tier")}>
                        {tierOptions.map(([id, text]) => (
                          <button
                            key={id}
                            type="button"
                            data-testid={`cost-node-tier-${id}`}
                            aria-pressed={activeTier === id}
                            onClick={() => setTierFilter(id)}
                            className={cx(
                              "sp-touch-hit tnum inline-flex h-6 items-center rounded-control border px-2 text-micro transition-colors pointer-coarse:h-7 pointer-coarse:px-2.5",
                              FOCUS_RING,
                              activeTier === id
                                ? "border-info/40 bg-info-tint font-medium text-info"
                                : "border-surface-border bg-surface text-muted-foreground hover:bg-surface-hover",
                            )}
                          >
                            {text}
                          </button>
                        ))}
                      </div>
                      <ul className="divide-y divide-border/50 text-caption" data-testid="cost-node-models">
                        {visibleModels.map((m) => {
                          const tier = m.tier ?? "fixed_subscription";
                          const tok = m.tokens.input + m.tokens.output + m.tokens.cache_write + m.tokens.cache_read;
                          return (
                            <li key={`${m.source}:${m.model}`} className="flex min-w-0 items-baseline justify-between gap-2 py-1">
                              <span
                                className="flex min-w-0 items-baseline gap-1.5"
                                title={`${m.source} · ${m.model}`}
                              >
                                <span
                                  className={cx(
                                    "shrink-0 rounded px-1 py-px text-micro",
                                    tier === "internal_free"
                                      ? "bg-success/10 text-success"
                                      : tier === "payg_api"
                                        ? "bg-info-tint text-info"
                                        : tier === "external_key"
                                          ? "bg-wait-tint text-warning"
                                          : "bg-inset text-muted-foreground",
                                  )}
                                >
                                  {billingTierBadgeLabel(tier, locale)}
                                </span>
                                <span className="min-w-0 truncate font-mono text-muted-foreground">
                                  {m.source} · {m.model}
                                </span>
                              </span>
                              <span className="tnum flex shrink-0 items-center gap-1.5 text-micro text-foreground">
                                <span className="hidden text-faint-foreground sm:inline">{m.messages} msgs</span>
                                <span>
                                  {formatTokens(tok)} tok
                                  {" · "}
                                  {m.usd === null ? unpricedWord(locale) : formatUsd(m.usd)}
                                </span>
                                {m.usd !== null && m.unpriced_tokens > 0 && (
                                  <UnpricedMark
                                    text={unpricedShort(m.unpriced_tokens, locale) ?? ""}
                                  />
                                )}
                              </span>
                            </li>
                          );
                        })}
                      </ul>
                    </>
                  )}
                </div>
              </Card>
            );
          })()}
          <CostCoverage view={coverageView(data, locale)} />
          {recon && <CostReconciliation view={recon} />}
          <Card className="min-w-0">
            <CardHeader
              icon={<CircleDollarSign size={14} />}
              title={`${t("支出明细", "Breakdown")} · ${label}`}
              meta={
                <span className="text-caption text-faint-foreground">
                  {t("点击行查看详情", "Click a row to open it")}
                </span>
              }
            />
            <div className="grid grid-cols-1 lg:grid-cols-3 [&>*]:min-w-0">
              <Rows title="Missions" rows={figures.missions} />
              <Rows title="Tasks" rows={figures.tasks} more={figures.tasks_more} />
              <Rows title="Agents" rows={figures.agents} more={figures.agents_more} />
            </div>
          </Card>
        </div>
        )
      ) : (
        <Loading
          label={t("正在加载费用统计…", "Loading cost overview…")}
          className="mx-auto flex max-w-[1440px] flex-col gap-4"
        >
          <div className="grid grid-cols-2 gap-3 lg:grid-cols-4">
            {[0, 1, 2, 3].map((i) => (
              <Skeleton key={i} width="100%" height={84} radius={10} />
            ))}
          </div>
          <Skeleton width="100%" height={180} radius={12} />
          <Skeleton width="100%" height={200} radius={12} />
        </Loading>
      )}
    </PageShell>
  );
}
