import { Activity, ArrowRight, ChevronDown, KeyRound, Layers, Lock, Network, Server, TriangleAlert, Wallet } from "lucide-react";

import {
  availabilityText,
  availabilityTone,
  billingTierLabel,
  channelStateLabel,
  fetchSubscriptions,
  fetchSubscriptionTraffic,
  formatMicroUsd,
  formatQuotaPct,
  formatTokenVolume,
  isChannelExpiringSoon,
  isLocalQuotaExpiringSoon,
  peekSubscriptions,
  peekSubscriptionTraffic,
  poolsSummary,
  sortChannelsByReset,
  sortLocalQuotasByReset,
  type QuotaPool,
  type Subscriptions,
  type SubscriptionTraffic,
  type UnifiedChannel,
} from "../../subscriptions";
import { useStorePoll } from "../../storePoll";
import { relativeTime } from "../../format";
import {
  Ago, CAPS_LABEL, Card, CardHeader, EmptyState, FOCUS_RING, Field, LiveStatus, NoticeBanner, PageShell, StatTile, cx, tr, useLocale, useNow, type Locale,
} from "../ui";
import { Loading, Skeleton } from "../ui/skeleton";

const TAG_CLS = "rounded bg-surface-hover px-1.5 py-0.5 text-micro text-muted-foreground";
export const warmSubscriptions = async (): Promise<void> => {
  await fetchSubscriptions(new AbortController().signal);
};

function poolShortLabel(pool: QuotaPool): string {
  if (pool.accounts.length === 1 && pool.accounts[0]) return pool.accounts[0];
  const parts = pool.id.split(":");
  return parts[parts.length - 1] || pool.id;
}

function topologyLanes(pools: readonly QuotaPool[], locale: Locale): QuotaPool[] {
  const keepAndBudget: QuotaPool[] = [];
  const nodeByProvider = new Map<string, QuotaPool>();
  for (const pool of pools) {
    if (pool.source !== "node") {
      keepAndBudget.push(pool);
      continue;
    }
    const key = `node:${pool.provider}`;
    const existing = nodeByProvider.get(key);
    if (!existing) {
      nodeByProvider.set(key, {
        ...pool,
        id: key,
        accounts: [tr(locale, `${pool.provider} · 本机`, `${pool.provider} · local`)],
        authorized_nodes: [...pool.authorized_nodes],
        active_nodes: [...pool.active_nodes],
      });
    } else {
      existing.available = existing.available || pool.available;
      existing.availability = existing.available ? "available" : "unavailable";
      existing.leases_in_use += pool.leases_in_use;
      existing.authorized_nodes = Array.from(new Set([...existing.authorized_nodes, ...pool.authorized_nodes]));
      existing.active_nodes = Array.from(new Set([...existing.active_nodes, ...pool.active_nodes]));
    }
  }
  return [...keepAndBudget, ...Array.from(nodeByProvider.values())];
}

function KeepTopologyGraph(p: { pools: readonly QuotaPool[] }) {
  const { locale, t } = useLocale();
  const pools = topologyLanes(p.pools, locale);
  if (pools.length === 0) return null;

  const sources: Array<{ id: string; label: string }> = [];
  if (pools.some((x) => x.source.includes("keep"))) sources.push({ id: "keep", label: "Keep Vault" });
  if (pools.some((x) => x.source === "node")) sources.push({ id: "node", label: t("节点本机", "Node local") });
  if (pools.some((x) => x.source.includes("budget"))) sources.push({ id: "budget", label: t("预算账本", "Budget") });

  const machineSet = new Set<string>();
  const activeMachines = new Set<string>();
  for (const pool of pools) {
    for (const n of pool.authorized_nodes) machineSet.add(n);
    for (const n of pool.active_nodes) {
      machineSet.add(n);
      activeMachines.add(n);
    }
  }
  const machines = Array.from(machineSet).sort();

  const rowH = 42;
  const rows = Math.max(sources.length, pools.length, machines.length, 1);
  const height = Math.max(120, rows * rowH + 28);
  const width = 860;
  const colX = { src: 16, pool: 256, node: 636 };
  const colW = { src: 144, pool: 268, node: 208 };
  const boxH = 30;
  const centerY = (idx: number, total: number) => {
    const span = total * rowH;
    const top = (height - span) / 2;
    return top + idx * rowH + rowH / 2;
  };
  const srcY = new Map(sources.map((s, i) => [s.id, centerY(i, sources.length)]));
  const poolY = new Map(pools.map((pool, i) => [pool.id, centerY(i, pools.length)]));
  const nodeY = new Map(machines.map((m, i) => [m, centerY(i, machines.length)]));

  const curve = (x1: number, y1: number, x2: number, y2: number) => {
    const mx = (x1 + x2) / 2;
    return `M ${x1} ${y1} C ${mx} ${y1}, ${mx} ${y2}, ${x2} ${y2}`;
  };

  return (
    <div className="overflow-x-auto px-4 py-3">
      <svg
        viewBox={`0 0 ${width} ${height}`}
        className="h-auto w-full min-w-[640px]"
        role="img"
        aria-label={t("Keep 凭据与集群节点拓扑图", "Keep credential and fleet topology")}
      >
        {pools.map((pool) => {
          const py = poolY.get(pool.id) ?? 0;
          const srcId = pool.source.includes("keep") ? "keep" : pool.source === "node" ? "node" : "budget";
          const sy = srcY.get(srcId);
          return sy !== undefined ? (
            <path
              key={`s-${pool.id}`}
              d={curve(colX.src + colW.src, sy, colX.pool, py)}
              fill="none"
              className="stroke-surface-border"
              strokeWidth={1.5}
            />
          ) : null;
        })}
        {pools.flatMap((pool) => {
          const py = poolY.get(pool.id) ?? 0;
          const activeSet = new Set(pool.active_nodes);
          const allTargets = Array.from(new Set([...pool.authorized_nodes, ...pool.active_nodes]));
          return allTargets.map((m) => {
            const my = nodeY.get(m);
            if (my === undefined) return null;
            const isActive = activeSet.has(m);
            return (
              <path
                key={`e-${pool.id}-${m}`}
                d={curve(colX.pool + colW.pool, py, colX.node, my)}
                fill="none"
                className={isActive ? "stroke-success" : "stroke-surface-border"}
                strokeWidth={isActive ? 2.2 : 1.2}
                strokeDasharray={isActive ? undefined : "4 4"}
                opacity={isActive ? 0.95 : 0.7}
              />
            );
          });
        })}
        {sources.map((s) => {
          const y = (srcY.get(s.id) ?? 0) - boxH / 2;
          return (
            <g key={s.id} transform={`translate(${colX.src}, ${y})`}>
              <rect width={colW.src} height={boxH} rx={6} className="fill-inset stroke-surface-border" />
              <text x={12} y={19} className="fill-foreground text-[12px] font-medium">
                {s.label}
              </text>
            </g>
          );
        })}
        {pools.map((pool) => {
          const y = (poolY.get(pool.id) ?? 0) - boxH / 2;
          const label = poolShortLabel(pool);
          const cap =
            pool.max_concurrency !== null
              ? `${pool.leases_in_use}/${pool.max_concurrency}`
              : String(pool.leases_in_use);
          return (
            <g key={pool.id} transform={`translate(${colX.pool}, ${y})`}>
              <rect width={colW.pool} height={boxH} rx={6} className="fill-surface stroke-surface-border" />
              <circle cx={14} cy={15} r={4} className={pool.available ? "fill-success" : "fill-warning"} />
              <text x={26} y={19} className="fill-foreground font-mono text-[11.5px]">
                {label.length > 22 ? `${label.slice(0, 21)}…` : label}
              </text>
              <text x={colW.pool - 10} y={19} textAnchor="end" className="fill-muted-foreground font-mono text-[10.5px]">
                {cap}
              </text>
            </g>
          );
        })}
        {machines.map((m) => {
          const y = (nodeY.get(m) ?? 0) - boxH / 2;
          const active = activeMachines.has(m);
          return (
            <g key={m} transform={`translate(${colX.node}, ${y})`}>
              <title>{m}</title>
              <rect
                width={colW.node}
                height={boxH}
                rx={6}
                className={active ? "fill-surface stroke-success" : "fill-inset stroke-surface-border"}
              />
              <text x={12} y={19} className="fill-foreground font-mono text-[11.5px] font-medium">
                {m.length > 15 ? `${m.slice(0, 14)}…` : m}
              </text>
              <text
                x={colW.node - 10}
                y={19}
                textAnchor="end"
                className={active ? "fill-success text-[10.5px] font-medium" : "fill-faint-foreground text-[10.5px]"}
              >
                {active ? t("在用", "active") : t("待命", "standby")}
              </text>
            </g>
          );
        })}
      </svg>
    </div>
  );
}

const EXPIRING_CHIP_CLS = "rounded bg-wait-tint px-1.5 py-0.5 text-micro font-semibold text-warning";

function ChannelGrid(p: {
  title: string;
  subtitle: string;
  channels: readonly UnifiedChannel[];
  now: number;
  testId: string;
}) {
  const { locale, t } = useLocale();
  const sorted = sortChannelsByReset(p.channels, p.now);
  const expiringCount = sorted.filter((ch) => isChannelExpiringSoon(ch, p.now)).length;
  return (
    <Card data-testid={p.testId}>
      <CardHeader
        icon={<Layers size={14} />}
        title={p.title}
        meta={<span className="flex flex-wrap items-center gap-1.5">{expiringCount > 0 && <span data-testid="quota-expiring-summary" className={cx("tnum", EXPIRING_CHIP_CLS)}>{t(`${expiringCount} 项 <24h 临期`, `${expiringCount} expiring <24h`)}</span>}<span className="tnum text-micro text-muted-foreground">{p.subtitle}</span></span>}
      />
      {sorted.length === 0 ? (
        <p className="px-4 py-3 text-caption text-faint-foreground">
          {t("当前分组暂无渠道记录。", "No channels in this category yet.")}
        </p>
      ) : (
        <div className="grid grid-cols-1 gap-2.5 px-3 py-3 sm:grid-cols-2 sm:px-4 sm:py-3.5 lg:grid-cols-3">
          {sorted.map((ch) => {
            const pct = ch.weekly_pct ?? ch.five_hour_pct;
            const low = pct !== null && pct <= 15;
            const expiringSoon = isChannelExpiringSoon(ch, p.now);
            const tone =
              ch.state === "deprecated" || (ch.state === "active" && low)
                ? "text-warning"
                : ch.state === "standby_disabled"
                  ? "text-muted-foreground"
                  : "text-success";
            const barTone =
              ch.state === "deprecated" || (ch.state === "active" && low)
                ? "bg-warning"
                : ch.state === "standby_disabled"
                  ? "bg-muted-foreground/50"
                  : "bg-success";
            return (
              <div
                key={ch.id}
                data-channel-card={ch.id}
                className={cx("flex min-w-0 flex-col gap-2 rounded-control bg-inset/55 p-3", expiringSoon && "ring-1 ring-inset ring-warning/35")}
              >
                <div className="flex min-w-0 items-baseline justify-between gap-2 text-caption">
                  <span className="truncate font-mono font-medium text-foreground" title={ch.label}>
                    {ch.label}
                  </span>
                  <span className={cx("tnum shrink-0 text-micro font-medium", tone)}>
                    {pct !== null ? `${pct}%` : channelStateLabel(ch.state, locale)}
                  </span>
                </div>
                {pct !== null && (
                  <div className="h-1.5 w-full overflow-hidden rounded-full bg-inset">
                    <div
                      className={cx("h-full rounded-full", barTone)}
                      style={{ width: `${Math.max(pct > 0 ? 4 : 0, Math.min(100, pct))}%` }}
                    />
                  </div>
                )}
                <div className="flex flex-wrap items-center gap-1.5 text-micro">
                  {expiringSoon && <span data-testid="quota-expiring-chip" className={EXPIRING_CHIP_CLS}>{t("P0 临期优先", "Expiring soon")}</span>}
                  <span className={TAG_CLS}>{billingTierLabel(ch.billing_tier, locale)}</span>
                  <span className={cx("rounded px-1.5 py-0.5 text-micro", ch.state === "active" ? "bg-success/15 text-success" : "bg-inset text-muted-foreground")}>
                    {channelStateLabel(ch.state, locale)}
                  </span>
                  {ch.counted_once && ch.shared_nodes.length > 1 && (
                    <span className="rounded bg-ok-tint px-1.5 py-0.5 text-micro text-accent-ink">
                      {t("跨机去重", "counted once")}
                    </span>
                  )}
                </div>
                <div className="tnum flex flex-wrap items-center gap-x-2.5 gap-y-0.5 text-micro text-faint-foreground">
                  {(ch.five_hour_pct !== null || ch.five_hour_reset_at_ms !== null) && (
                    <span>
                      5h {ch.five_hour_pct !== null ? `${ch.five_hour_pct}%` : "—"}
                      {ch.five_hour_reset_at_ms !== null && (
                        <> ({t("重置 ", "resets ")}<Ago ms={ch.five_hour_reset_at_ms} />)</>
                      )}
                    </span>
                  )}
                  {(ch.weekly_pct !== null || ch.weekly_reset_at_ms !== null) && (
                    <span>
                      {t("周 ", "wk ")}{ch.weekly_pct !== null ? `${ch.weekly_pct}%` : "—"}
                      {ch.weekly_reset_at_ms !== null && (
                        <> ({t("重置 ", "resets ")}<Ago ms={ch.weekly_reset_at_ms} />)</>
                      )}
                    </span>
                  )}
                  {pct === null && ch.note && <span className="truncate font-mono" title={ch.note}>{ch.note}</span>}
                </div>
                <div className="mt-auto flex flex-wrap items-center justify-between gap-1.5 pt-0.5 text-micro text-faint-foreground">
                  <div className="flex flex-wrap items-center gap-1">
                    {ch.shared_nodes.map((n) => (
                      <span key={n} className="rounded bg-inset px-1.5 py-0.5 font-mono text-micro text-muted-foreground">
                        {n}
                      </span>
                    ))}
                  </div>
                  <span className="tnum shrink-0"><Ago ms={ch.last_probed_ms} /></span>
                </div>
              </div>
            );
          })}
        </div>
      )}
    </Card>
  );
}

export function SubscriptionsView() {
  const { locale, t } = useLocale();
  const now = useNow(60_000);
  const poll = useStorePoll<Subscriptions>("subscriptions", fetchSubscriptions, 15_000, {
    initial: peekSubscriptions,
  });
  const trafficPoll = useStorePoll<SubscriptionTraffic>(
    "subscription-traffic-24h",
    fetchSubscriptionTraffic,
    30_000,
    { initial: peekSubscriptionTraffic },
  );
  const data = poll.data;
  const traffic = trafficPoll.data;
  const keep = data?.keep ?? null;

  return (
    <PageShell
      repeatsNav={false}
      title={
        <span className="flex min-w-0 items-center gap-1.5 sm:gap-2">
          <KeyRound size={15} className="shrink-0 text-faint-foreground sm:size-[17px]" aria-hidden="true" />
          <h1 className="line-clamp-1 break-words text-label font-semibold tracking-tight text-foreground sm:text-title">
            <span className="sm:hidden">{t("订阅与凭据", "Subscriptions")}</span>
            <span className="hidden sm:inline">{t("订阅与运行时凭据状态", "Subscriptions & runtime capacity")}</span>
          </h1>
        </span>
      }
      actions={
        <>
          <span
            data-testid="subscriptions-readonly-badge"
            className="inline-flex h-6 items-center gap-1 rounded-chip bg-inset px-2 text-micro font-medium text-muted-foreground"
          >
            <Lock size={11} aria-hidden="true" />
            {t("只读实时状态", "Read-only live truth")}
          </span>
          <LiveStatus error={poll.error} label={t("订阅", "subscriptions")} />
        </>
      }
      bodyClassName="p-4 sm:p-5"
    >
      <div className="mx-auto flex w-full max-w-[1440px] flex-col gap-4">
        {data === null ? (
          <Card>
            <Loading
              label={t("正在读取运行时订阅状态…", "Reading live subscription state…")}
              className="space-y-2 p-4"
            >
              <Skeleton width={220} height={16} />
              <Skeleton width="100%" height={80} radius={10} />
            </Loading>
          </Card>
        ) : (
          (() => {
            const qs = data.quota_summary;
            const frontier = data.channels.filter((c) => c.group === "frontier_core");
            const other = data.channels.filter((c) => c.group !== "frontier_core");
            const sortedLocalQuotas = sortLocalQuotasByReset(data.local_quotas, now);
            const expiringLocalCount = sortedLocalQuotas.filter((q) => isLocalQuotaExpiringSoon(q, now)).length;
            return (
              <>
                {qs && qs.stale_sources.length > 0 && (
                  <div data-testid="subscriptions-stale-warning">
                    <NoticeBanner tone="warn" icon={<TriangleAlert size={14} aria-hidden="true" />}>
                      {t(
                        `以下配额数据源已过期（>10 分钟未更新）：${qs.stale_sources.join(", ")}`,
                        `Stale quota sources (>10m since last update): ${qs.stale_sources.join(", ")}`,
                      )}
                    </NoticeBanner>
                  </div>
                )}

                {qs && (
                  <Card className="px-4 py-3 sm:hidden" data-testid="subscriptions-mobile-summary">
                    <div className="flex items-baseline justify-between gap-2">
                      <div>
                        <div className="text-micro font-medium text-faint-foreground">{t("主力周余量", "Active weekly avg")}</div>
                        <div className="tnum mt-0.5 font-mono text-[1.75rem] font-semibold leading-tight text-foreground">
                          {formatQuotaPct(qs.active_weekly_pct)}
                        </div>
                      </div>
                      <span className="tnum text-micro text-muted-foreground">
                        {t(`全部订阅 ${formatQuotaPct(qs.all_weekly_pct)} · 7d`, `All ${formatQuotaPct(qs.all_weekly_pct)} · 7d`)}
                      </span>
                    </div>
                    <dl className="mt-2.5 divide-y divide-surface-border/70 border-t border-surface-border/70 text-caption">
                      <div className="flex items-center justify-between gap-2 py-2">
                        <dt className="shrink-0 text-muted-foreground">{t("最紧瓶颈", "Bottleneck")}</dt>
                        <dd className="tnum min-w-0 truncate text-right font-mono text-foreground" title={qs.bottleneck?.label}>
                          {qs.bottleneck
                            ? `${qs.bottleneck.label} · ${qs.bottleneck.remaining_pct}%`
                            : t("无受限池", "None")}
                        </dd>
                      </div>
                      <div className="flex items-center justify-between gap-2 py-2">
                        <dt className="shrink-0 text-muted-foreground">{t("前沿主渠道", "Frontier")}</dt>
                        <dd className="tnum text-right text-foreground">
                          {t(`${frontier.length} 账号 · 均值 ${formatQuotaPct(qs.frontier_active_weekly_pct)}`, `${frontier.length} accts · ${formatQuotaPct(qs.frontier_active_weekly_pct)}`)}
                        </dd>
                      </div>
                      <div className="flex items-center justify-between gap-2 pt-2">
                        <dt className="shrink-0 text-muted-foreground">{t("备用与按量", "Standby / PAYG")}</dt>
                        <dd className="tnum text-right text-foreground">
                          {t(`${other.length} 个渠道 · 非按量 ${qs.other_active_non_pct_count} 活跃`, `${other.length} pools · ${qs.other_active_non_pct_count} active`)}
                        </dd>
                      </div>
                    </dl>
                  </Card>
                )}

                <div className={cx("grid grid-cols-2 gap-2.5 lg:grid-cols-4", qs && "hidden sm:grid")} data-testid="subscriptions-top-strip">
                  {(qs
                    ? ([
                        [
                          t("主力周余量", "Active weekly avg"),
                          formatQuotaPct(qs.active_weekly_pct),
                          t(
                            `全部订阅 ${formatQuotaPct(qs.all_weekly_pct)} · 7d 窗口`,
                            `All pools ${formatQuotaPct(qs.all_weekly_pct)} · 7d window`,
                          ),
                        ],
                        [
                          t("最紧瓶颈", "Tightest bottleneck"),
                          qs.bottleneck ? `${qs.bottleneck.remaining_pct}%` : "—",
                          qs.bottleneck
                            ? `${qs.bottleneck.label}${qs.bottleneck.reset_at_ms !== null ? ` · ${t("重置 ", "resets ")}${relativeTime(qs.bottleneck.reset_at_ms, locale)}` : ""}`
                            : t("无活跃百分比受限池", "No active percentage bottleneck"),
                        ],
                        [
                          t("前沿主渠道", "Frontier core avg"),
                          formatQuotaPct(qs.frontier_active_weekly_pct),
                          t(
                            `${frontier.length} 个主账号 · 含备用 ${formatQuotaPct(qs.frontier_all_weekly_pct)}`,
                            `${frontier.length} primary · all ${formatQuotaPct(qs.frontier_all_weekly_pct)}`,
                          ),
                        ],
                        [
                          t("备用与按量", "Standby & PAYG"),
                          `${other.length}`,
                          qs.other_standby_weekly_pct !== null
                            ? t(
                                `备用周余量 ${formatQuotaPct(qs.other_standby_weekly_pct)} · 非按量 ${qs.other_active_non_pct_count} 活跃`,
                                `Standby wk ${formatQuotaPct(qs.other_standby_weekly_pct)} · non-pct ${qs.other_active_non_pct_count}`,
                              )
                            : t(
                                `非按量 ${qs.other_active_non_pct_count} 活跃`,
                                `Non-pct ${qs.other_active_non_pct_count} active`,
                              ),
                        ],
                      ] as const)
                    : ([
                        [
                          t("活跃额度池", "Active quota pools"),
                          `${data.counts.available_pools} / ${data.counts.pools}`,
                          t("共享池按份去重计数", "Shared pools counted once"),
                        ],
                        [
                          t("Keep 在途租约", "Live Keep leases"),
                          data.counts.leases_in_use,
                          keep?.available
                            ? t(`节点 ${keep.node ?? "本机"} 已连接`, `Node ${keep.node ?? "local"} connected`)
                            : t("Keep 守护进程未连接", "Keep daemon unavailable"),
                        ],
                        [t("预算账号", "Budget accounts"), data.counts.accounts, t("来自 PostgreSQL 账本", "From PostgreSQL ledger")],
                        [
                          t("可路由预设", "Routable presets"),
                          `${data.counts.routable_presets} / ${data.counts.presets}`,
                          t("同步自评级目录", "Synced from grading catalog"),
                        ],
                      ] as const)
                  ).map(([label, value, sub]) => (
                    <StatTile key={label} label={label} value={value} sub={sub} />
                  ))}
                </div>

                {data.channels.length > 0 && (
                  <>
                    <ChannelGrid
                      testId="subscriptions-frontier-grid"
                      title={t("核心前沿订阅", "Frontier core")}
                      subtitle={t(`Claude · Codex · AGY · ${frontier.length} 账号`, `Claude · Codex · AGY · ${frontier.length}`)}
                      channels={frontier}
                      now={now}
                    />
                    <ChannelGrid
                      testId="subscriptions-other-grid"
                      title={t("其他渠道", "Other channels")}
                      subtitle={t(`备用 · 按量 · ${other.length} 个`, `Standby · PAYG · ${other.length}`)}
                      channels={other}
                      now={now}
                    />
                  </>
                )}

                <Card>
                  <CardHeader
                    icon={<Activity size={14} />}
                    title={t("24h Token 流量概览", "24h token traffic")}
                    meta={
                      <a
                        href="#/cost"
                        className={cx(
                          "inline-flex min-h-7 items-center gap-1 rounded-chip px-1.5 py-0.5 text-micro font-medium text-muted-foreground hover:bg-surface-hover hover:text-foreground pointer-coarse:min-h-11 pointer-coarse:px-2.5",
                          FOCUS_RING,
                        )}
                      >
                        {t("完整费用与流量账本", "Full cost & traffic ledger")}
                        <ArrowRight size={11} aria-hidden="true" />
                      </a>
                    }
                  />
                  {traffic === null ? (
                    <p className="px-4 py-3 text-caption text-faint-foreground">
                      {t("正在汇总最近 24 小时 Token 流量…", "Aggregating 24h token traffic…")}
                    </p>
                  ) : traffic.total_tokens === 0 && traffic.node_usage_tokens === 0 ? (
                    <p className="px-4 py-3 text-caption text-faint-foreground">
                      {t("最近 24 小时暂无已记录的模型 Token 流量。", "No model token traffic recorded in the last 24h.")}
                    </p>
                  ) : (
                    <div className="space-y-3 px-4 py-3">
                      <dl className="grid grid-cols-2 gap-3 text-caption sm:grid-cols-4">
                        <Field label={t("24h 总 Token", "24h total tokens")} value={formatTokenVolume(traffic.total_tokens)} />
                        <Field
                          label={t("输入 / 输出", "Input / Output")}
                          value={`${formatTokenVolume(traffic.input_tokens)} / ${formatTokenVolume(traffic.output_tokens)}`}
                        />
                        <Field label={t("缓存读写", "Cache tokens")} value={formatTokenVolume(traffic.cache_tokens)} />
                        <Field
                          label={t("节点采集流量", "Fleet node usage")}
                          value={formatTokenVolume(traffic.node_usage_tokens)}
                        />
                      </dl>
                      {traffic.models.length > 0 && (
                        <ul className="space-y-2">
                          {traffic.models.map((row) => {
                            const maxTok = traffic.models[0]?.total_tokens || 1;
                            const pct = Math.max(4, Math.round((row.total_tokens / maxTok) * 100));
                            return (
                              <li key={row.model} className="space-y-1">
                                <div className="flex items-baseline justify-between gap-2 text-micro">
                                  <span className="truncate font-mono text-foreground" title={row.model}>{row.model}</span>
                                  <span className="tnum shrink-0 text-muted-foreground">
                                    {formatTokenVolume(row.total_tokens)}
                                    {" · "}
                                    {t("入 ", "in ")}
                                    {formatTokenVolume(row.input)}
                                    {" / "}
                                    {t("出 ", "out ")}
                                    {formatTokenVolume(row.output)}
                                  </span>
                                </div>
                                <div className="h-1.5 w-full overflow-hidden rounded-full bg-inset">
                                  <div className="h-full rounded-full bg-accent" style={{ width: `${pct}%` }} />
                                </div>
                              </li>
                            );
                          })}
                        </ul>
                      )}
                    </div>
                  )}
                </Card>

                <details
                  data-testid="subscriptions-ops-details"
                  className="group rounded-card border border-surface-border bg-surface"
                >
                  <summary className="flex cursor-pointer list-none items-center justify-between gap-2 px-4 py-3 text-caption font-medium text-foreground select-none hover:bg-surface-hover pointer-coarse:min-h-11">
                    <span className="flex items-center gap-2">
                      <ChevronDown size={14} className="text-muted-foreground transition-transform group-open:rotate-180" aria-hidden="true" />
                      {t("运维明细", "Operational diagnostics")}
                    </span>
                    <span className="flex flex-wrap items-center gap-1.5">
                      {expiringLocalCount > 0 && <span className={cx("tnum", EXPIRING_CHIP_CLS)}>{t(`${expiringLocalCount} 探针 <24h 临期`, `${expiringLocalCount} probe${expiringLocalCount === 1 ? "" : "s"} <24h`)}</span>}
                      <span className="tnum text-micro text-muted-foreground">
                        {t(
                          `${data.counts.pools} 池 · ${data.local_quotas.length} 探针 · ${data.counts.routable_presets}/${data.counts.presets} 预设`,
                          `${data.counts.pools} pools · ${data.local_quotas.length} probes · ${data.counts.routable_presets}/${data.counts.presets} presets`,
                        )}
                      </span>
                    </span>
                  </summary>
                  <div className="flex flex-col gap-4 border-t border-surface-border p-4">

            <Card>
              <CardHeader
                icon={<Server size={14} />}
                title={t("Keep 守护进程与在途租约", "Keep daemon & held leases")}
                meta={
                  <span
                    className={cx(
                      "text-caption font-medium",
                      keep?.available ? "text-success" : "text-warning",
                    )}
                  >
                    {keep?.available ? t("已连接", "connected") : t("不可用", "unavailable")}
                  </span>
                }
              />
              <div className="space-y-3 px-4 py-3 text-caption">
                <dl className="grid grid-cols-1 gap-3 sm:grid-cols-4">
                  <Field label={t("节点", "Node")} value={keep?.node ?? t("未知", "unknown")} />
                  <Field label={t("模式", "Mode")} value={keep?.mode ?? t("未连接", "disconnected")} />
                  <Field
                    label={t("最近联系", "Last contact")}
                    value={<Ago ms={keep?.last_contact_ms ?? null} />}
                  />
                  <Field
                    label={t("心跳延迟", "Contact age")}
                    value={
                      keep?.clock_skew_ms == null
                        ? t("未知", "unknown")
                        : `${Math.round((keep.clock_skew_ms / 1000) * 10) / 10}s${keep.stale ? t("（过期）", " (stale)") : ""}`
                    }
                  />
                </dl>
                {keep !== null && !keep.available && keep.reason !== null && (
                  <p className="text-micro text-warning">{keep.reason}</p>
                )}
                {keep && keep.leases.length > 0 ? (
                  <div className="rounded-control border border-surface-border bg-inset/40">
                    <div className={cx("border-b border-surface-border px-3 py-1.5", CAPS_LABEL)}>
                      {t(`在途租约（${keep.leases.length}）`, `Held leases (${keep.leases.length})`)}
                    </div>
                    <ul className="divide-y divide-surface-border">
                      {keep.leases.map((lease) => (
                        <li
                          key={lease.lease_id}
                          className="flex flex-wrap items-baseline gap-x-3 gap-y-1 px-3 py-2 text-caption"
                        >
                          <span className="font-mono text-foreground">{lease.entry_id}</span>
                          <span className={TAG_CLS}>{lease.provider}</span>
                          <span className="font-mono text-micro text-muted-foreground">{lease.lease_id}</span>
                          <span className="min-w-0 truncate text-muted-foreground" title={lease.session ?? lease.route}>{lease.session ?? lease.route}</span>
                          {lease.node && <span className="text-micro text-faint-foreground">{lease.node}</span>}
                          <span className="tnum ml-auto text-micro text-faint-foreground">
                            {t("到期 ", "expires ")}
                            <Ago ms={lease.expires_at_ms} />
                          </span>
                        </li>
                      ))}
                    </ul>
                  </div>
                ) : (
                  <p className="text-micro text-faint-foreground">
                    {t("当前没有活跃的 Keep 凭据租约。", "No active Keep credential leases right now.")}
                  </p>
                )}
              </div>
            </Card>

            <Card>
              <CardHeader
                icon={<Network size={14} />}
                title={t("Keep 账号与机器拓扑", "Keep accounts & node topology")}
                meta={
                  <span className="text-micro text-muted-foreground">
                    {t("绿实线 = 正在使用租约 · 虚线 = 已授权待命", "Solid green = active lease · Dashed = authorized standby")}
                  </span>
                }
              />
              {data.pools.length === 0 ? (
                <p className="px-4 py-3 text-caption text-faint-foreground">
                  {t("暂无可绘制的凭据池拓扑。", "No credential pools to visualize yet.")}
                </p>
              ) : (
                <KeepTopologyGraph pools={data.pools} />
              )}
            </Card>

            <Card>
              <CardHeader
                icon={<Server size={14} />}
                title={t("各机本机订阅配额（官方实时探针）", "Per-node local subscription quotas")}
                meta={<span className="flex flex-wrap items-center gap-1.5">{expiringLocalCount > 0 && <span className={cx("tnum", EXPIRING_CHIP_CLS)}>{t(`${expiringLocalCount} 项 <24h 临期`, `${expiringLocalCount} expiring <24h`)}</span>}<span className="tnum text-micro text-muted-foreground">{sortedLocalQuotas.length}</span></span>}
              />
              {sortedLocalQuotas.length === 0 ? (
                <p className="px-4 py-3 text-caption text-faint-foreground">{t("等待节点心跳上报本机 CLI 配额探针（每 5 分钟本地刷新，零凭据离机）。", "Waiting for local CLI quota probes on node heartbeats (refreshed every 5m locally).")}</p>
              ) : (
                <div className="grid grid-cols-1 gap-2.5 p-4 sm:grid-cols-2 lg:grid-cols-3">
                  {sortedLocalQuotas.map((q) => {
                    const knownPct = q.remaining_pct;
                    const pct = q.disabled ? 0 : (knownPct ?? 0);
                    const expiringSoon = isLocalQuotaExpiringSoon(q, now);
                    const familyLabel = q.family === "gemini" ? "Gemini" : q.family === "claude_gpt" ? "Claude / GPT" : q.family?.trim() || null;
                    const engineLabel = q.profile?.trim() ? `${q.engine}:${q.profile}` : q.engine;
                    return (
                      <div key={`${q.node}-${q.engine}-${q.profile}-${q.family}`} className={cx("min-w-0 space-y-2 rounded-control border bg-surface p-3", expiringSoon ? "border-warning/40" : "border-surface-border")}>
                        <div className="flex items-baseline justify-between gap-2 text-caption">
                          <span className="truncate font-mono font-medium text-foreground" title={familyLabel ? `${q.node} · ${familyLabel}` : q.node}>
                            {familyLabel ? `${q.node} · ${familyLabel}` : q.node}
                          </span>
                          <span className="flex shrink-0 items-center gap-1.5">
                            {expiringSoon && <span data-testid="quota-expiring-chip" className={EXPIRING_CHIP_CLS}>{t("P0 临期优先", "Expiring soon")}</span>}
                            <span className={cx("tnum text-micro font-medium", q.available ? "text-success" : "text-warning")}>
                              {q.disabled ? t("已禁用", "disabled") : knownPct === null ? "—" : `${pct}%`}
                            </span>
                          </span>
                        </div>
                        <div className="h-1.5 w-full overflow-hidden rounded-full bg-inset"><div className={cx("h-full rounded-full", q.available ? "bg-success" : "bg-warning")} style={{ width: `${knownPct === null ? 0 : Math.max(q.available ? 4 : 0, Math.min(100, pct))}%` }} /></div>
                        <div className="flex flex-wrap items-center gap-x-2 gap-y-0.5 text-micro text-faint-foreground">
                          <span className="font-mono">{engineLabel}</span>
                          {(q.five_hour_pct !== null || q.five_hour_reset_at_ms !== null) && (
                            <span className="tnum">
                              · 5h {q.five_hour_pct !== null ? `${q.five_hour_pct}%` : "—"}
                              {q.five_hour_reset_at_ms !== null && (
                                <> ({t("重置 ", "resets ")}<Ago ms={q.five_hour_reset_at_ms} />)</>
                              )}
                            </span>
                          )}
                          {(q.weekly_pct !== null || q.weekly_reset_at_ms !== null) && (
                            <span className="tnum">
                              · {t("周 ", "wk ")}{q.weekly_pct !== null ? `${q.weekly_pct}%` : "—"}
                              {q.weekly_reset_at_ms !== null && (
                                <> ({t("重置 ", "resets ")}<Ago ms={q.weekly_reset_at_ms} />)</>
                              )}
                            </span>
                          )}
                          {q.five_hour_reset_at_ms === null && q.weekly_reset_at_ms === null && q.reset_at_ms !== null && (
                            <span className="tnum">· {t("重置 ", "resets ")}<Ago ms={q.reset_at_ms} /></span>
                          )}
                        </div>
                      </div>
                    );
                  })}
                </div>
              )}
            </Card>

            <Card>
              <CardHeader
                icon={<KeyRound size={14} />}
                title={t("共享额度池", "Shared quota pools")}
                meta={
                  <span className="text-caption text-muted-foreground">
                    {poolsSummary(data.pools, locale)}
                  </span>
                }
              />
              {data.pools.length === 0 ? (
                <div className="p-4">
                  <EmptyState
                    icon={<KeyRound size={18} />}
                    title={t("当前无活跃额度池", "No active quota pools")}
                    hint={t(
                      "额度池由运行中的 Keep 租约与 PostgreSQL 预算账号实时汇总，无需手工登记。",
                      "Quota pools aggregate live Keep leases and PostgreSQL budget accounts automatically.",
                    )}
                  />
                </div>
              ) : (
                <div className="grid grid-cols-1 gap-2.5 p-4 sm:grid-cols-2 lg:grid-cols-3">
                  {data.pools.map((pool) => (
                    <div
                      key={pool.id}
                      className="min-w-0 rounded-control border border-surface-border bg-surface p-3"
                    >
                      <div className="flex min-w-0 items-baseline gap-2">
                        <span
                          className="min-w-0 truncate font-mono text-caption font-medium text-foreground"
                          title={pool.id}
                        >
                          {pool.id}
                        </span>
                        <span
                          className={cx(
                            "ml-auto shrink-0 text-micro font-medium",
                            availabilityTone(pool.availability),
                          )}
                        >
                          {availabilityText(pool.availability, pool.unavailable_reason, locale)}
                        </span>
                      </div>
                      <div className="mt-1 flex flex-wrap items-center gap-x-2 gap-y-0.5 text-micro text-faint-foreground">
                        <span>{pool.provider}</span>
                        <span>·</span>
                        <span>{pool.kind ?? pool.source}</span>
                        <span className="tnum">
                          · {t("在途 ", "leases ")}
                          {pool.leases_in_use}
                          {pool.max_concurrency !== null ? `/${pool.max_concurrency}` : ""}
                        </span>
                        {pool.cooldown_until_ms !== null && (
                          <span className="text-warning">
                            · {t("恢复 ", "resets ")}
                            <Ago ms={pool.cooldown_until_ms} />
                          </span>
                        )}
                      </div>
                      <div className="mt-1.5 flex flex-wrap items-center gap-1.5 text-micro">
                        <span className="text-faint-foreground">{t("在用:", "Active:")}</span>
                        {pool.active_nodes.length > 0 ? (
                          pool.active_nodes.map((n) => (
                            <span key={`a-${n}`} className="rounded bg-success/15 px-1.5 py-0.5 font-mono text-success">
                              {n}
                            </span>
                          ))
                        ) : (
                          <span className="text-faint-foreground">{t("无", "none")}</span>
                        )}
                      </div>
                      {pool.authorized_nodes.length > 0 && (
                        <div className="mt-1 flex flex-wrap items-center gap-1.5 text-micro">
                          <span className="text-faint-foreground">{t("授权:", "Allowed:")}</span>
                          {pool.authorized_nodes.map((n) => (
                            <span key={`z-${n}`} className={TAG_CLS}>
                              {n}
                            </span>
                          ))}
                        </div>
                      )}
                      {pool.accounts.length > 0 && (
                        <div className="mt-1 truncate font-mono text-micro text-muted-foreground" title={`${t("账号 ", "accounts ")}${pool.accounts.join(", ")}`}>
                          {t("账号 ", "accounts ")}
                          {pool.accounts.join(", ")}
                        </div>
                      )}
                    </div>
                  ))}
                </div>
              )}
            </Card>

            <Card>
              <CardHeader
                icon={<Wallet size={14} />}
                title={t("预算账号账本", "Budget accounts")}
                meta={
                  <span className="tnum text-caption text-faint-foreground">
                    {t(
                      `${data.accounts.length} 个账号`,
                      `${data.accounts.length} account${data.accounts.length === 1 ? "" : "s"}`,
                    )}
                  </span>
                }
              />
              {data.accounts.length === 0 ? (
                <p className="px-4 py-3 text-caption text-faint-foreground">
                  {t("尚未在 PostgreSQL 中配置预算账号。", "No budget accounts recorded in PostgreSQL.")}
                </p>
              ) : (
                <ul className="divide-y divide-surface-border">
                  {data.accounts.map((a) => (
                    <li
                      key={a.account_id}
                      className="flex flex-wrap items-center justify-between gap-2 px-4 py-3 text-caption"
                    >
                      <div className="min-w-0 space-y-0.5">
                        <div className="flex flex-wrap items-center gap-2">
                          <span className="font-mono font-medium text-foreground">
                            {a.account_id}
                          </span>
                          {[a.provider, a.billing_kind].map((tag) => (
                            <span key={tag} className={TAG_CLS}>{tag}</span>
                          ))}
                          <span className={cx("text-micro font-medium", a.status === "active" ? "text-success" : "text-warning")}>
                            {a.status === "active"
                              ? t("正常", "active")
                              : a.status === "exhausted"
                                ? t("耗尽", "exhausted")
                                : a.status === "disabled"
                                  ? t("已停用", "disabled")
                                  : a.status}
                          </span>
                        </div>
                        {a.status_reason && <p className="text-micro text-muted-foreground">{a.status_reason}</p>}
                      </div>
                      <div className="tnum flex flex-wrap items-center gap-3 text-micro text-muted-foreground">
                        {[
                          [t("已花 ", "spent "), formatMicroUsd(a.spent_micro_usd)],
                          [t("在途预留 ", "reserved "), formatMicroUsd(a.in_flight_reserved_micro_usd)],
                        ].map(([lbl, val]) => (
                          <span key={lbl}>
                            {lbl}
                            <strong className="text-foreground">{val}</strong>
                          </span>
                        ))}
                        {a.budget_micro_usd !== null && (
                          <span>
                            {t("剩余 ", "available ")}
                            <strong className="text-foreground">{formatMicroUsd(a.available_micro_usd)}</strong>
                            {" / "}
                            {formatMicroUsd(a.budget_micro_usd)}
                          </span>
                        )}
                      </div>
                    </li>
                  ))}
                </ul>
              )}
            </Card>

            <Card>
              <CardHeader
                icon={<Layers size={14} />}
                title={t("可路由模型预设", "Routable model presets")}
                meta={
                  <a
                    href="#/grading"
                    className={cx(
                      "inline-flex min-h-7 items-center gap-1 rounded-chip px-1.5 py-0.5 text-micro font-medium text-muted-foreground hover:bg-surface-hover hover:text-foreground pointer-coarse:min-h-11 pointer-coarse:px-2.5",
                      FOCUS_RING,
                    )}
                  >
                    {t("评级目录", "Grading catalog")}
                    <ArrowRight size={11} aria-hidden="true" />
                  </a>
                }
              />
              {data.presets.length === 0 ? (
                <p className="px-4 py-3 text-caption text-faint-foreground">
                  {t(
                    "评级目录中暂无已登记的模型预设。",
                    "No model presets registered in the grading catalog.",
                  )}
                </p>
              ) : (
                <ul className="divide-y divide-surface-border">
                  {data.presets.map((p) => (
                    <li
                      key={p.preset_id}
                      className="flex flex-wrap items-center justify-between gap-2 px-4 py-2.5 text-caption"
                    >
                      <div className="flex min-w-0 flex-wrap items-center gap-2">
                        <span className="font-mono font-medium text-foreground">{p.preset_id}</span>
                        <span className="text-micro text-muted-foreground">
                          {p.engine_label} / {p.model_label}
                        </span>
                        <span className="rounded bg-inset px-1.5 py-0.5 font-mono text-micro text-faint-foreground">
                          {p.profile}
                        </span>
                      </div>
                      <div className="flex flex-wrap items-center gap-2 text-micro">
                        {p.routing_grade && (
                          <span className="rounded bg-info-tint px-1.5 py-0.5 font-mono font-medium uppercase text-info">
                            {p.routing_grade}
                          </span>
                        )}
                        <span className={p.routable ? "font-medium text-success" : "text-muted-foreground"}>
                          {p.routable
                            ? t("可路由", "routable")
                            : p.cooling_until_ms !== null
                              ? t("冷却中", "cooling")
                              : p.state === "active"
                                ? t("启用", "active")
                                : p.state === "disabled"
                                  ? t("停用", "disabled")
                                  : p.state === "demoted"
                                    ? t("降级", "demoted")
                                    : p.state === "unexamined"
                                      ? t("未考核", "unexamined")
                                      : p.state}
                        </span>
                      </div>
                    </li>
                  ))}
                </ul>
              )}
            </Card>

                  </div>
                </details>

                <p className="px-1 pb-2 text-micro text-faint-foreground">
                  {t(
                    "本页为纯只读实时视图：直接展示去重订阅余量、Keep 守护进程在途租约、PostgreSQL 预算账号与评级目录中的真实预设，绝不读取或暴露任何凭据值。",
                    "Strictly read-only live view: shows deduplicated subscription quotas, live Keep leases, PostgreSQL budget accounts, and graded presets without reading or exposing credentials.",
                  )}
                </p>
              </>
            );
          })()
        )}
      </div>
    </PageShell>
  );
}
