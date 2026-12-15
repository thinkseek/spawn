import { ArrowRight, KeyRound, Layers, Lock, Server, Wallet } from "lucide-react";

import { fetchSubscriptions, peekSubscriptions } from "../../api";
import {
  availabilityText,
  availabilityTone,
  formatMicroUsd,
  poolsSummary,
  type Subscriptions,
} from "../../subscriptions";
import { useStorePoll } from "../../storePoll";
import {
  Ago, CAPS_LABEL, Card, CardHeader, EmptyState, FOCUS_RING, Field, LiveStatus, PageShell, StatTile, cx, useLocale,
} from "../ui";
import { Loading, Skeleton } from "../ui/skeleton";

const TAG_CLS = "rounded bg-surface-hover px-1.5 py-0.5 text-micro text-muted-foreground";
export const warmSubscriptions = async (): Promise<void> => {
  await fetchSubscriptions(new AbortController().signal);
};

export function SubscriptionsView() {
  const { locale, t } = useLocale();
  const poll = useStorePoll<Subscriptions>("subscriptions", fetchSubscriptions, 15_000, {
    initial: peekSubscriptions,
  });
  const data = poll.data;
  const keep = data?.keep ?? null;

  return (
    <PageShell
      title={
        <span className="flex items-center gap-2">
          <KeyRound size={17} className="text-faint-foreground" aria-hidden="true" />
          <h1 className="truncate text-body font-semibold text-foreground">
            {t("订阅与运行时凭据状态", "Subscriptions & runtime capacity")}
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
      bodyClassName="p-4 sm:p-6"
    >
      <div className="mx-auto flex w-full max-w-[1280px] flex-col gap-4">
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
          <>
            <div className="grid grid-cols-2 gap-3 lg:grid-cols-4">
              {(
                [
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
                ] as const
              ).map(([label, value, sub]) => (
                <StatTile key={label} label={label} value={value} sub={sub} />
              ))}
            </div>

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
                <dl className="grid gap-3 sm:grid-cols-4">
                  <Field label={t("节点", "Node")} value={keep?.node ?? t("未知", "unknown")} />
                  <Field label={t("模式", "Mode")} value={keep?.mode ?? t("未连接", "disconnected")} />
                  <Field
                    label={t("最近联系", "Last contact")}
                    value={<Ago ms={keep?.last_contact_ms ?? null} />}
                  />
                  <Field
                    label={t("时钟偏移", "Clock skew")}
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
                          <span className="min-w-0 truncate text-muted-foreground">{lease.session ?? lease.route}</span>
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
                <div className="grid gap-2.5 p-4 sm:grid-cols-2 lg:grid-cols-3">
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
                        <span>{pool.source}</span>
                        {pool.leases_in_use > 0 && (
                          <span className="tnum">
                            · {t(`${pool.leases_in_use} 个在途租约`, `${pool.leases_in_use} active leases`)}
                          </span>
                        )}
                        {pool.nodes.length > 0 && <span>· {pool.nodes.join(", ")}</span>}
                      </div>
                      {pool.accounts.length > 0 && (
                        <div className="mt-1 truncate font-mono text-micro text-muted-foreground">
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
                            {a.status}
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
                      "inline-flex items-center gap-1 rounded-chip px-1.5 py-0.5 text-micro font-medium text-muted-foreground hover:bg-surface-hover hover:text-foreground",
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
                              : p.state}
                        </span>
                      </div>
                    </li>
                  ))}
                </ul>
              )}
            </Card>

            <p className="px-1 pb-2 text-micro text-faint-foreground">
              {t(
                "本页为纯只读实时视图：直接展示 Keep 守护进程在途租约、PostgreSQL 预算账号与评级目录中的真实预设，绝不读取或暴露任何凭据值。",
                "Strictly read-only live view: reads real Keep leases, PostgreSQL budget accounts, and graded model presets without reading or exposing credentials.",
              )}
            </p>
          </>
        )}
      </div>
    </PageShell>
  );
}
