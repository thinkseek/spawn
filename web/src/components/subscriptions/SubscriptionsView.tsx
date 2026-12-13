import type { ReactNode } from "react";
import { ArrowRight, KeyRound, Layers, Lock, Server, Wallet } from "lucide-react";

import { fetchSubscriptions, peekSubscriptions } from "../../subscriptionsApi";
import {
  availabilityText,
  availabilityTone,
  formatMicroUsd,
  poolsSummary,
  type Subscriptions,
} from "../../subscriptions";
import { useStorePoll } from "../../storePoll";
import {
  Ago,
  Card,
  CardHeader,
  EmptyState,
  FOCUS_RING,
  LiveStatus,
  PageHeader,
  cx,
  tr,
  useLocale,
} from "../ui";
import { Loading, Skeleton } from "../ui/skeleton";

const POLL_MS = 15_000;

/** Warm `GET /api/subscriptions` on pointer/idle prefetch. */
export async function warmSubscriptions(): Promise<void> {
  await fetchSubscriptions(new AbortController().signal);
}

function Field({ label, value }: { label: string; value: ReactNode }) {
  return (
    <div className="min-w-0">
      <dt className="text-micro font-medium uppercase tracking-[0.08em] text-faint-foreground">{label}</dt>
      <dd className="min-w-0 break-words text-caption text-foreground">{value}</dd>
    </div>
  );
}

function StatTile({ label, value, hint }: { label: string; value: ReactNode; hint?: string }) {
  return (
    <Card className="p-3.5">
      <div className="text-micro font-medium uppercase tracking-[0.08em] text-faint-foreground">{label}</div>
      <div className="tnum mt-1 text-title font-semibold text-foreground">{value}</div>
      {hint && <div className="mt-0.5 text-micro text-muted-foreground">{hint}</div>}
    </Card>
  );
}

/** Read-only Settings → Subscriptions view (`#/settings/subscriptions`).
 * Displays live Keep daemon status & held leases, PostgreSQL budget accounts &
 * shared quota pools, and real routable model presets from `GET /api/subscriptions`. */
export function SubscriptionsView() {
  const { locale } = useLocale();
  const poll = useStorePoll<Subscriptions>(
    "subscriptions",
    fetchSubscriptions,
    POLL_MS,
    { initial: peekSubscriptions },
  );
  const data = poll.data;
  const keep = data?.keep ?? null;

  return (
    <main className="flex min-h-0 min-w-0 flex-1 flex-col bg-page-canvas">
      <PageHeader
        title={
          <span className="flex items-center gap-2">
            <KeyRound size={17} className="text-faint-foreground" aria-hidden="true" />
            <h1 className="truncate text-body font-semibold text-foreground">
              {tr(locale, "订阅与运行时凭据状态", "Subscriptions & runtime capacity")}
            </h1>
          </span>
        }
        repeatsNav
      >
        <span
          data-testid="subscriptions-readonly-badge"
          className="inline-flex h-6 items-center gap-1 rounded-chip bg-inset px-2 text-micro font-medium text-muted-foreground"
        >
          <Lock size={11} aria-hidden="true" />
          {tr(locale, "只读实时状态", "Read-only live truth")}
        </span>
        <LiveStatus error={poll.error} label={tr(locale, "订阅", "subscriptions")} />
      </PageHeader>

      <div className="min-h-0 flex-1 overflow-y-auto p-4 sm:p-6">
        <div className="mx-auto flex w-full max-w-[1280px] flex-col gap-4">
          {data === null ? (
            <Card>
              <div className="space-y-2 p-4">
                <Skeleton width={220} height={16} />
                <Skeleton width="100%" height={80} radius={10} />
              </div>
              <Loading label={tr(locale, "正在读取运行时订阅状态…", "Reading live subscription state…")} />
            </Card>
          ) : (
            <>
              <div className="grid grid-cols-2 gap-3 lg:grid-cols-4">
                <StatTile
                  label={tr(locale, "活跃额度池", "Active quota pools")}
                  value={`${data.counts.available_pools} / ${data.counts.pools}`}
                  hint={tr(locale, "共享池按份去重计数", "Shared pools counted once")}
                />
                <StatTile
                  label={tr(locale, "Keep 在途租约", "Live Keep leases")}
                  value={data.counts.leases_in_use}
                  hint={
                    keep?.available
                      ? tr(locale, `节点 ${keep.node ?? "本机"} 已连接`, `Node ${keep.node ?? "local"} connected`)
                      : tr(locale, "Keep 守护进程未连接", "Keep daemon unavailable")
                  }
                />
                <StatTile
                  label={tr(locale, "预算账号", "Budget accounts")}
                  value={data.counts.accounts}
                  hint={tr(locale, "来自 PostgreSQL 账本", "From PostgreSQL ledger")}
                />
                <StatTile
                  label={tr(locale, "可路由预设", "Routable presets")}
                  value={`${data.counts.routable_presets} / ${data.counts.presets}`}
                  hint={tr(locale, "同步自评级目录", "Synced from grading catalog")}
                />
              </div>

              <Card>
                <CardHeader
                  icon={<Server size={14} />}
                  title={tr(locale, "Keep 守护进程与在途租约", "Keep daemon & held leases")}
                  meta={
                    <span className={keep?.available ? "text-caption font-medium text-success" : "text-caption font-medium text-warning"}>
                      {keep?.available
                        ? tr(locale, "已连接", "connected")
                        : tr(locale, "不可用", "unavailable")}
                    </span>
                  }
                />
                <div className="space-y-3 px-4 py-3 text-caption">
                  <dl className="grid gap-3 sm:grid-cols-4">
                    <Field label={tr(locale, "节点", "Node")} value={keep?.node ?? tr(locale, "未知", "unknown")} />
                    <Field label={tr(locale, "模式", "Mode")} value={keep?.mode ?? tr(locale, "未连接", "disconnected")} />
                    <Field label={tr(locale, "最近联系", "Last contact")} value={<Ago ms={keep?.last_contact_ms ?? null} />} />
                    <Field
                      label={tr(locale, "时钟偏移", "Clock skew")}
                      value={
                        keep?.clock_skew_ms === null || keep?.clock_skew_ms === undefined
                          ? tr(locale, "未知", "unknown")
                          : `${Math.round((keep.clock_skew_ms / 1000) * 10) / 10}s${keep.stale ? tr(locale, "（过期）", " (stale)") : ""}`
                      }
                    />
                  </dl>
                  {keep !== null && !keep.available && keep.reason !== null && (
                    <p className="text-micro text-warning">{keep.reason}</p>
                  )}
                  {keep && keep.leases.length > 0 ? (
                    <div className="rounded-control border border-surface-border bg-inset/40">
                      <div className="border-b border-surface-border px-3 py-1.5 text-micro font-medium uppercase tracking-[0.08em] text-faint-foreground">
                        {tr(locale, `在途租约（${keep.leases.length}）`, `Held leases (${keep.leases.length})`)}
                      </div>
                      <ul className="divide-y divide-surface-border">
                        {keep.leases.map((lease) => (
                          <li key={lease.lease_id} className="flex flex-wrap items-baseline gap-x-3 gap-y-1 px-3 py-2 text-caption">
                            <span className="font-mono text-foreground">{lease.entry_id}</span>
                            <span className="rounded bg-surface-hover px-1.5 py-0.5 text-micro text-muted-foreground">
                              {lease.provider}
                            </span>
                            <span className="font-mono text-micro text-muted-foreground">{lease.lease_id}</span>
                            <span className="min-w-0 truncate text-muted-foreground">{lease.session ?? lease.route}</span>
                            {lease.node && <span className="text-micro text-faint-foreground">{lease.node}</span>}
                            <span className="tnum ml-auto text-micro text-faint-foreground">
                              {tr(locale, "到期 ", "expires ")}
                              <Ago ms={lease.expires_at_ms} />
                            </span>
                          </li>
                        ))}
                      </ul>
                    </div>
                  ) : (
                    <p className="text-micro text-faint-foreground">
                      {tr(locale, "当前没有活跃的 Keep 凭据租约。", "No active Keep credential leases right now.")}
                    </p>
                  )}
                </div>
              </Card>

              <Card>
                <CardHeader
                  icon={<KeyRound size={14} />}
                  title={tr(locale, "共享额度池", "Shared quota pools")}
                  meta={<span className="text-caption text-muted-foreground">{poolsSummary(data.pools, locale)}</span>}
                />
                {data.pools.length === 0 ? (
                  <div className="p-4">
                    <EmptyState
                      icon={<KeyRound size={18} />}
                      title={tr(locale, "当前无活跃额度池", "No active quota pools")}
                      hint={tr(
                        locale,
                        "额度池由运行中的 Keep 租约与 PostgreSQL 预算账号实时汇总，无需手工登记。",
                        "Quota pools aggregate live Keep leases and PostgreSQL budget accounts automatically.",
                      )}
                    />
                  </div>
                ) : (
                  <div className="grid gap-2.5 p-4 sm:grid-cols-2 lg:grid-cols-3">
                    {data.pools.map((pool) => (
                      <div key={pool.id} className="min-w-0 rounded-control border border-surface-border bg-surface p-3">
                        <div className="flex min-w-0 items-baseline gap-2">
                          <span className="min-w-0 truncate font-mono text-caption font-medium text-foreground" title={pool.id}>
                            {pool.id}
                          </span>
                          <span className={cx("ml-auto shrink-0 text-micro font-medium", availabilityTone(pool.availability))}>
                            {availabilityText(pool.availability, pool.unavailable_reason, locale)}
                          </span>
                        </div>
                        <div className="mt-1 flex flex-wrap items-center gap-x-2 gap-y-0.5 text-micro text-faint-foreground">
                          <span>{pool.provider}</span>
                          <span>·</span>
                          <span>{pool.source}</span>
                          {pool.leases_in_use > 0 && (
                            <>
                              <span>·</span>
                              <span className="tnum">
                                {tr(locale, `${pool.leases_in_use} 个在途租约`, `${pool.leases_in_use} active leases`)}
                              </span>
                            </>
                          )}
                          {pool.nodes.length > 0 && (
                            <>
                              <span>·</span>
                              <span>{pool.nodes.join(", ")}</span>
                            </>
                          )}
                        </div>
                        {pool.accounts.length > 0 && (
                          <div className="mt-1 truncate font-mono text-micro text-muted-foreground">
                            {tr(locale, "账号 ", "accounts ")}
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
                  title={tr(locale, "预算账号账本", "Budget accounts")}
                  meta={
                    <span className="tnum text-caption text-faint-foreground">
                      {tr(locale, `${data.accounts.length} 个账号`, `${data.accounts.length} account${data.accounts.length === 1 ? "" : "s"}`)}
                    </span>
                  }
                />
                {data.accounts.length === 0 ? (
                  <p className="px-4 py-3 text-caption text-faint-foreground">
                    {tr(locale, "尚未在 PostgreSQL 中配置预算账号。", "No budget accounts recorded in PostgreSQL.")}
                  </p>
                ) : (
                  <ul className="divide-y divide-surface-border">
                    {data.accounts.map((account) => (
                      <li key={account.account_id} className="flex flex-wrap items-center justify-between gap-2 px-4 py-3 text-caption">
                        <div className="min-w-0 space-y-0.5">
                          <div className="flex flex-wrap items-center gap-2">
                            <span className="font-mono font-medium text-foreground">{account.account_id}</span>
                            <span className="rounded bg-surface-hover px-1.5 py-0.5 text-micro text-muted-foreground">
                              {account.provider}
                            </span>
                            <span className="rounded bg-surface-hover px-1.5 py-0.5 text-micro text-muted-foreground">
                              {account.billing_kind}
                            </span>
                            <span className={cx("text-micro font-medium", account.status === "active" ? "text-success" : "text-warning")}>
                              {account.status}
                            </span>
                          </div>
                          {account.status_reason && (
                            <p className="text-micro text-muted-foreground">{account.status_reason}</p>
                          )}
                        </div>
                        <div className="tnum flex flex-wrap items-center gap-3 text-micro text-muted-foreground">
                          <span>
                            {tr(locale, "已花 ", "spent ")}
                            <strong className="text-foreground">{formatMicroUsd(account.spent_micro_usd)}</strong>
                          </span>
                          <span>
                            {tr(locale, "在途预留 ", "reserved ")}
                            <strong className="text-foreground">{formatMicroUsd(account.in_flight_reserved_micro_usd)}</strong>
                          </span>
                          {account.budget_micro_usd !== null && (
                            <span>
                              {tr(locale, "剩余 ", "available ")}
                              <strong className="text-foreground">{formatMicroUsd(account.available_micro_usd)}</strong>
                              {" / "}
                              {formatMicroUsd(account.budget_micro_usd)}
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
                  title={tr(locale, "可路由模型预设", "Routable model presets")}
                  meta={
                    <a
                      href="#/grading"
                      className={cx(
                        "inline-flex items-center gap-1 rounded-chip px-1.5 py-0.5 text-micro font-medium text-muted-foreground hover:bg-surface-hover hover:text-foreground",
                        FOCUS_RING,
                      )}
                    >
                      {tr(locale, "评级目录", "Grading catalog")}
                      <ArrowRight size={11} aria-hidden="true" />
                    </a>
                  }
                />
                {data.presets.length === 0 ? (
                  <p className="px-4 py-3 text-caption text-faint-foreground">
                    {tr(locale, "评级目录中暂无已登记的模型预设。", "No model presets registered in the grading catalog.")}
                  </p>
                ) : (
                  <ul className="divide-y divide-surface-border">
                    {data.presets.map((preset) => (
                      <li key={preset.preset_id} className="flex flex-wrap items-center justify-between gap-2 px-4 py-2.5 text-caption">
                        <div className="flex min-w-0 flex-wrap items-center gap-2">
                          <span className="font-mono font-medium text-foreground">{preset.preset_id}</span>
                          <span className="text-micro text-muted-foreground">
                            {preset.engine_label} / {preset.model_label}
                          </span>
                          <span className="rounded bg-inset px-1.5 py-0.5 font-mono text-micro text-faint-foreground">
                            {preset.profile}
                          </span>
                        </div>
                        <div className="flex flex-wrap items-center gap-2 text-micro">
                          {preset.routing_grade && (
                            <span className="rounded bg-info-tint px-1.5 py-0.5 font-mono font-medium uppercase text-info">
                              {preset.routing_grade}
                            </span>
                          )}
                          <span className={preset.routable ? "font-medium text-success" : "text-muted-foreground"}>
                            {preset.routable
                              ? tr(locale, "可路由", "routable")
                              : preset.cooling_until_ms !== null
                                ? tr(locale, "冷却中", "cooling")
                                : preset.state}
                          </span>
                        </div>
                      </li>
                    ))}
                  </ul>
                )}
              </Card>

              <p className="px-1 pb-2 text-micro text-faint-foreground">
                {tr(
                  locale,
                  "本页为纯只读实时视图：直接展示 Keep 守护进程在途租约、PostgreSQL 预算账号与评级目录中的真实预设，绝不读取或暴露任何凭据值。",
                  "Strictly read-only live view: reads real Keep leases, PostgreSQL budget accounts, and graded model presets without reading or exposing credentials.",
                )}
              </p>
            </>
          )}
        </div>
      </div>
    </main>
  );
}
