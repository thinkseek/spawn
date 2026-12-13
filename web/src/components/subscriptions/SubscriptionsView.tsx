import { useCallback, useEffect, useMemo, useState, type ReactNode } from "react";
import { KeyRound, Link2, RefreshCw, ShieldOff, TriangleAlert } from "lucide-react";

import {
  connectCandidate,
  connectKeepEntry,
  discoverSubscriptions,
  fetchSubscriptions,
  reauthSubscription,
  revokeSubscription,
  verifySubscription,
} from "../../subscriptionsApi";
import {
  accountText,
  availabilityText,
  availabilityTone,
  modelsText,
  nextProbeText,
  planText,
  poolsSummary,
  quotaSourceText,
  quotaText,
  sharedPoolText,
  slotsText,
  type Subscription,
  type SubscriptionCandidate,
  type Subscriptions,
} from "../../subscriptions";
import {
  Ago,
  Button,
  Card,
  CardHeader,
  EmptyState,
  LiveStatus,
  PageHeader,
  cx,
  tr,
  useLocale,
  useNow,
} from "../ui";
import { Loading, Skeleton } from "../ui/skeleton";

const POLL_MS = 15_000;
const PROVIDERS = ["anthropic", "openai", "google", "deepseek"] as const;

function stateText(subscription: Subscription, locale: "zh" | "en"): string {
  if (subscription.state === "revoked") return tr(locale, "已撤销", "revoked");
  if (subscription.state === "reauth_required") return tr(locale, "需要重新授权", "reauth required");
  return tr(locale, "已接入", "connected");
}

function Field({ label, value }: { label: string; value: ReactNode }) {
  return (
    <div className="min-w-0">
      <dt className="text-micro font-medium uppercase tracking-[0.08em] text-faint-foreground">{label}</dt>
      <dd className="min-w-0 break-words text-caption text-foreground">{value}</dd>
    </div>
  );
}

function SubscriptionCard({
  subscription,
  busy,
  onVerify,
  onReauth,
  onRevoke,
}: {
  subscription: Subscription;
  busy: string | null;
  onVerify: () => void;
  onReauth: () => void;
  onRevoke: () => void;
}) {
  const { locale } = useLocale();
  const now = useNow(POLL_MS);
  const leaseExpiry = subscription.leases
    .map((lease) => lease.expires_at_ms)
    .filter((ms): ms is number => ms !== null)
    .sort((a, b) => a - b)[0];
  return (
    <Card className="min-w-0">
      <CardHeader
        title={
          <span className="flex min-w-0 flex-wrap items-center gap-2">
            <KeyRound size={15} className="shrink-0 text-faint-foreground" />
            <span className="min-w-0 truncate">{subscription.label}</span>
            <span className="rounded bg-surface-hover px-1.5 py-0.5 text-micro text-muted-foreground">
              {subscription.provider}
            </span>
            <span
              className={cx(
                "rounded px-1.5 py-0.5 text-micro font-medium",
                subscription.state === "revoked"
                  ? "bg-surface-hover text-faint-foreground"
                  : "bg-surface-hover text-muted-foreground",
              )}
            >
              {stateText(subscription, locale)}
            </span>
          </span>
        }
        meta={
          <span className={cx("text-caption font-medium", availabilityTone(subscription.availability))}>
            {availabilityText(subscription.availability, subscription.unavailable_reason, locale)}
          </span>
        }
      />
      <div className="grid gap-3 px-4 py-3 sm:grid-cols-2 lg:grid-cols-3">
        <dl className="grid gap-2 sm:col-span-2 lg:col-span-3 lg:grid-cols-3">
          <Field
            label={tr(locale, "账号", "Account")}
            value={
              <span>
                {accountText(subscription, locale)}
                {subscription.identity === "unknown" && (
                  <span className="ml-1 text-faint-foreground">
                    {tr(locale, "（无法跨节点合并）", "(not merged across nodes)")}
                  </span>
                )}
              </span>
            }
          />
          <Field label={tr(locale, "套餐", "Plan")} value={planText(subscription.plan, locale)} />
          <Field
            label={tr(locale, "允许模型", "Allowed models")}
            value={modelsText(subscription.allowed_models, locale)}
          />
          <Field
            label={tr(locale, "可执行节点", "Nodes")}
            value={subscription.node ?? tr(locale, "未知", "unknown")}
          />
          <Field
            label={tr(locale, "并发占用", "Concurrency")}
            value={slotsText(subscription.slots, locale)}
          />
          <Field
            label={tr(locale, "额度来源", "Quota source")}
            value={`${quotaSourceText(subscription.quota.source, locale)} · ${quotaText(subscription.quota, locale)}`}
          />
          <Field
            label={tr(locale, "采集时间", "Collected")}
            value={<Ago ms={subscription.observed_at_ms} />}
          />
          <Field
            label={tr(locale, "下次探测", "Next probe")}
            value={nextProbeText(subscription.next_probe_at_ms, now, locale)}
          />
          <Field
            label={tr(locale, "预设", "Presets")}
            value={
              subscription.presets.length > 0
                ? subscription.presets.join(", ")
                : tr(locale, "未关联", "none")
            }
          />
        </dl>
        {subscription.leases.length > 0 && (
          <div className="min-w-0 rounded-control border border-surface-border p-2.5 sm:col-span-2 lg:col-span-3">
            <div className="text-micro font-medium uppercase tracking-[0.08em] text-faint-foreground">
              {tr(locale, "在途租约", "Leases in flight")}
            </div>
            <ul className="mt-1 space-y-1">
              {subscription.leases.map((lease) => (
                <li key={lease.lease_id} className="flex min-w-0 flex-wrap items-baseline gap-x-2 text-caption">
                  <span className="font-mono text-muted-foreground">{lease.lease_id}</span>
                  <span className="min-w-0 truncate">{lease.session ?? lease.route}</span>
                  <span className="text-faint-foreground">{lease.node}</span>
                  <span className="tnum ml-auto text-faint-foreground">
                    {tr(locale, "至 ", "until ")}
                    <Ago ms={lease.expires_at_ms} />
                  </span>
                </li>
              ))}
            </ul>
            {leaseExpiry !== undefined && subscription.state === "revoked" && (
              <p className="mt-1 text-micro text-faint-foreground">
                {tr(
                  locale,
                  "撤销后不再申请新租约；上述租约各自到期后失效。",
                  "No new lease is requested after revocation; each lease above ends at its own expiry.",
                )}
              </p>
            )}
          </div>
        )}
        {subscription.shared_pool && (
          <p className="text-micro text-muted-foreground sm:col-span-2 lg:col-span-3">
            {tr(locale, "该订阅与其他订阅共享同一额度池，可用额度只计一份。", "This subscription shares one quota pool; its availability is counted once.")}
          </p>
        )}
      </div>
      <div className="flex flex-wrap items-center gap-2 border-t border-surface-border px-4 py-2">
        <Button onClick={onVerify} title={tr(locale, "运行零费用的登录状态探测", "Run the zero-cost login status probe")}>
          <RefreshCw size={13} className={busy === "verify" ? "animate-spin" : undefined} />
          {tr(locale, "验证", "Verify")}
        </Button>
        <Button onClick={onReauth} title={tr(locale, "给出服务商自己的重新授权命令", "Show the provider's own sign-in command")}>
          <Link2 size={13} />
          {tr(locale, "重新授权", "Reauthorize")}
        </Button>
        <Button
          onClick={onRevoke}
          title={tr(locale, "停止新租约，保留在途租约至到期", "Stop new leases and keep the held ones until expiry")}
          className="text-destructive hover:text-destructive"
        >
          <ShieldOff size={13} />
          {tr(locale, "撤销", "Revoke")}
        </Button>
        {busy !== null && (
          <span className="text-micro text-faint-foreground">{tr(locale, "处理中…", "working…")}</span>
        )}
      </div>
    </Card>
  );
}

function DiscoverPanel({
  candidates,
  presets,
  setPresets,
  busy,
  onConnect,
  onClose,
}: {
  candidates: SubscriptionCandidate[];
  presets: string;
  setPresets: (value: string) => void;
  busy: string | null;
  onConnect: (candidate: SubscriptionCandidate) => void;
  onClose: () => void;
}) {
  const { locale } = useLocale();
  return (
    <Card>
      <CardHeader
        title={tr(locale, "本机已登录的服务商", "Providers signed in on this host")}
        meta={
          <Button onClick={onClose} title={tr(locale, "关闭", "Close")}>
            {tr(locale, "关闭", "Close")}
          </Button>
        }
      />
      <div className="space-y-2 px-4 py-3">
        <p className="text-caption text-muted-foreground">
          {tr(
            locale,
            "仅用服务商自带的零费用状态接口发现登录状态；Spawn 不读取、不复制凭据。",
            "Login state comes only from each provider's own zero-cost status interface; Spawn neither reads nor copies a credential.",
          )}
        </p>
        <label className="flex flex-wrap items-center gap-2 text-caption">
          <span className="text-muted-foreground">{tr(locale, "关联预设（逗号分隔）", "Presets (comma separated)")}</span>
          <input
            value={presets}
            onChange={(event) => setPresets(event.target.value)}
            placeholder="default, cheap"
            className="h-7 min-w-48 rounded-control border border-surface-border bg-surface px-2 text-caption text-foreground"
          />
        </label>
        {candidates.length === 0 ? (
          <p className="text-caption text-faint-foreground">{tr(locale, "没有发现已登录的服务商。", "No signed-in provider was found.")}</p>
        ) : (
          <ul className="divide-y divide-surface-border">
            {candidates.map((candidate) => (
              <li key={candidate.id} className="flex flex-wrap items-center gap-2 py-2 text-caption">
                <span className="font-medium text-foreground">{candidate.engine}</span>
                <span className="text-faint-foreground">{candidate.provider}</span>
                <span className={candidate.logged_in ? "text-success" : "text-muted-foreground"}>
                  {candidate.logged_in
                    ? tr(locale, "已登录", "signed in")
                    : tr(locale, "未登录", "not signed in")}
                </span>
                {candidate.account && <span className="font-mono text-muted-foreground">{candidate.account}</span>}
                {!candidate.logged_in && (
                  <code className="rounded bg-surface-hover px-1.5 py-0.5 text-micro text-muted-foreground">
                    {candidate.sign_in}
                  </code>
                )}
                <Button
                  onClick={() => onConnect(candidate)}
                  title={tr(locale, "接入这个已登录账号", "Connect this signed-in account")}
                  className="ml-auto"
                >
                  {busy === candidate.id ? tr(locale, "接入中…", "connecting…") : tr(locale, "接入", "Connect")}
                </Button>
              </li>
            ))}
          </ul>
        )}
      </div>
    </Card>
  );
}

export function SubscriptionsView() {
  const { locale } = useLocale();
  const [data, setData] = useState<Subscriptions | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [notice, setNotice] = useState<string | null>(null);
  const [busy, setBusy] = useState<string | null>(null);
  const [candidates, setCandidates] = useState<SubscriptionCandidate[] | null>(null);
  const [presets, setPresets] = useState("");
  const [keepProvider, setKeepProvider] = useState<string>("anthropic");
  const [keepEntry, setKeepEntry] = useState("");

  const load = useCallback((signal: AbortSignal) => {
    return fetchSubscriptions(signal).then(
      (next) => {
        setData(next);
        setError(null);
      },
      (cause: unknown) => {
        if (cause instanceof DOMException && cause.name === "AbortError") throw cause;
        setError(cause instanceof Error ? cause.message : String(cause));
      },
    );
  }, []);

  useEffect(() => {
    const controller = new AbortController();
    let timer: number | undefined;
    const tick = () => {
      void load(controller.signal).catch(() => undefined).finally(() => {
        if (!controller.signal.aborted) timer = window.setTimeout(tick, POLL_MS);
      });
    };
    tick();
    return () => {
      controller.abort();
      if (timer !== undefined) window.clearTimeout(timer);
    };
  }, [load]);

  const presetList = useMemo(
    () => presets.split(",").map((preset) => preset.trim()).filter((preset) => preset !== ""),
    [presets],
  );

  const after = useCallback(
    async (what: string, call: () => Promise<{ error: string | null; body: unknown }>) => {
      setNotice(null);
      const answer = await call();
      if (answer.error !== null) {
        setError(answer.error);
        return;
      }
      setError(null);
      setNotice(what);
      const controller = new AbortController();
      await load(controller.signal).catch(() => undefined);
    },
    [load],
  );

  const discover = useCallback(async () => {
    setBusy("discover");
    setError(null);
    try {
      const answer = await discoverSubscriptions();
      if (answer.error !== null) setError(answer.error);
      else setCandidates(answer.candidates);
    } finally {
      setBusy(null);
    }
  }, []);

  const connect = useCallback(
    async (candidate: SubscriptionCandidate) => {
      setBusy(candidate.id);
      await after(
        tr(locale, `已接入 ${candidate.engine}`, `Connected ${candidate.engine}`),
        () => connectCandidate(candidate.id, null, presetList),
      );
      setBusy(null);
    },
    [after, locale, presetList],
  );

  const connectKeep = useCallback(async () => {
    setBusy("keep");
    await after(
      tr(locale, "已关联 Keep 条目", "Linked the Keep entry"),
      () => connectKeepEntry(keepProvider, keepEntry.trim(), null, presetList),
    );
    setBusy(null);
  }, [after, keepEntry, keepProvider, locale, presetList]);

  const verify = useCallback(
    async (subscription: Subscription) => {
      setBusy(`${subscription.id}:verify`);
      await after(
        tr(locale, "已重新验证（零费用）", "Verified (zero cost)"),
        () => verifySubscription(subscription.id),
      );
      setBusy(null);
    },
    [after, locale],
  );

  const reauth = useCallback(
    async (subscription: Subscription) => {
      setBusy(`${subscription.id}:reauth`);
      await after(
        tr(
          locale,
          "请在服务商自己的环境中执行重新授权命令，然后点击验证。",
          "Run the provider's own sign-in command, then click Verify.",
        ),
        () => reauthSubscription(subscription.id),
      );
      setBusy(null);
    },
    [after, locale],
  );

  const revoke = useCallback(
    async (subscription: Subscription) => {
      if (!window.confirm(tr(locale, "撤销后不再申请新租约。确定撤销？", "No new lease is requested after revocation. Revoke?"))) {
        return;
      }
      setBusy(`${subscription.id}:revoke`);
      await after(
        tr(
          locale,
          "已撤销；不再申请新租约，在途租约各自到期后失效。",
          "Revoked; no new lease is requested, and each held lease ends at its own expiry.",
        ),
        () => revokeSubscription(subscription.id),
      );
      setBusy(null);
    },
    [after, locale],
  );

  const keep = data?.keep ?? null;
  const storageError = data && (!data.storage.durable || data.storage.error) ? data.storage.error : null;

  return (
    <main className="flex min-h-0 min-w-0 flex-1 flex-col bg-page-canvas">
      <PageHeader
        title={
          <span className="flex items-center gap-2">
            <KeyRound size={17} className="text-faint-foreground" />
            <span className="text-title font-semibold tracking-tight">{tr(locale, "订阅中心", "Subscriptions")}</span>
          </span>
        }
        repeatsNav
      >
        <LiveStatus error={error} label={tr(locale, "订阅", "subscriptions")} />
        <Button onClick={() => void discover()} title={tr(locale, "只读探测各服务商的登录状态", "Read each provider's login status (zero cost)")}>
          <RefreshCw size={13} className={busy === "discover" ? "animate-spin" : undefined} />
          {tr(locale, "发现本机登录", "Discover local logins")}
        </Button>
      </PageHeader>
      <div className="mx-auto flex w-full max-w-[1200px] flex-col gap-3 p-4 sm:p-5">
        {error !== null && (
          <div className="flex items-start gap-2 rounded-control border border-destructive/40 bg-fail-tint px-3 py-2 text-caption text-destructive">
            <TriangleAlert size={15} className="mt-px shrink-0" />
            <span className="min-w-0 break-words">{error}</span>
          </div>
        )}
        {notice !== null && (
          <div className="rounded-control border border-surface-border bg-surface px-3 py-2 text-caption text-muted-foreground">
            {notice}
          </div>
        )}
        {storageError !== null && (
          <div className="flex items-start gap-2 rounded-control border border-warning/40 bg-wait-tint px-3 py-2 text-caption text-warning">
            <TriangleAlert size={15} className="mt-px shrink-0" />
            <span className="min-w-0 break-words">
              {tr(locale, "订阅记录无法持久化：", "The subscription records are not durable: ")}
              {storageError}
            </span>
          </div>
        )}
        {data === null ? (
          <Card>
            <div className="space-y-2 p-4">
              <Skeleton width={220} height={16} />
              <Skeleton width="100%" height={80} radius={10} />
            </div>
            <Loading label={tr(locale, "正在读取订阅…", "Reading subscriptions…")} />
          </Card>
        ) : (
          <>
            <Card>
              <CardHeader
                title={tr(locale, "额度池", "Quota pools")}
                meta={
                  <span className="text-caption text-muted-foreground">
                    {poolsSummary(data.pools, locale)}
                  </span>
                }
              />
              <div className="grid gap-2 px-4 py-3 sm:grid-cols-2 lg:grid-cols-3">
                {data.pools.length === 0 ? (
                  <p className="text-caption text-faint-foreground sm:col-span-2 lg:col-span-3">
                    {tr(locale, "还没有额度池：接入一个账号或关联一个 Keep 条目。", "No quota pool yet: connect an account or link a Keep entry.")}
                  </p>
                ) : (
                  data.pools.map((pool) => (
                    <div key={pool.id} className="min-w-0 rounded-control border border-surface-border p-2.5">
                      <div className="flex min-w-0 items-baseline gap-2">
                        <span className="min-w-0 truncate font-mono text-caption text-foreground" title={pool.id}>
                          {pool.id}
                        </span>
                        <span className={cx("ml-auto shrink-0 text-micro", availabilityTone(pool.availability))}>
                          {pool.available ? tr(locale, "1 份额度", "1 quota") : availabilityText(pool.availability, pool.unavailable_reason, locale)}
                        </span>
                      </div>
                      <div className="mt-1 text-micro text-faint-foreground">
                        {pool.provider} · {slotsText(pool.slots, locale)}
                        {pool.nodes.length > 0 ? ` · ${pool.nodes.join(", ")}` : ""}
                      </div>
                      {pool.presets.length > 0 && (
                        <div className="mt-1 text-micro text-muted-foreground">
                          {tr(locale, "预设 ", "presets ")}
                          {pool.presets.join(", ")}
                        </div>
                      )}
                      {sharedPoolText(pool, locale) !== "" && (
                        <div className="mt-1 text-micro text-warning">{sharedPoolText(pool, locale)}</div>
                      )}
                    </div>
                  ))
                )}
              </div>
            </Card>

            <Card>
              <CardHeader
                title={tr(locale, "Keep 与节点", "Keep and nodes")}
                meta={
                  <span className={keep?.available ? "text-caption text-success" : "text-caption text-warning"}>
                    {keep?.available
                      ? tr(locale, "已连接", "connected")
                      : tr(locale, "不可用", "unavailable")}
                  </span>
                }
              />
              <div className="grid gap-2 px-4 py-3 text-caption sm:grid-cols-3">
                <Field label={tr(locale, "节点", "Node")} value={keep?.node ?? data.keep_node ?? tr(locale, "未知", "unknown")} />
                <Field label={tr(locale, "最近联系", "Last contact")} value={<Ago ms={keep?.last_contact_ms ?? null} />} />
                <Field
                  label={tr(locale, "时钟偏移", "Clock skew")}
                  value={
                    keep?.clock_skew_ms === null || keep?.clock_skew_ms === undefined
                      ? tr(locale, "未知", "unknown")
                      : `${Math.round((keep.clock_skew_ms / 1000) * 10) / 10}s${keep.stale ? tr(locale, "（过期）", " (stale)") : ""}`
                  }
                />
                {keep !== null && !keep.available && keep.reason !== null && (
                  <p className="text-micro text-warning sm:col-span-3">{keep.reason}</p>
                )}
              </div>
            </Card>

            {candidates !== null && (
              <DiscoverPanel
                candidates={candidates}
                presets={presets}
                setPresets={setPresets}
                busy={busy}
                onConnect={(candidate) => void connect(candidate)}
                onClose={() => setCandidates(null)}
              />
            )}

            <Card>
              <CardHeader title={tr(locale, "手动关联 Keep 条目", "Link a Keep entry")} />
              <div className="flex flex-wrap items-end gap-2 px-4 py-3">
                <label className="flex flex-col gap-1 text-micro text-faint-foreground">
                  {tr(locale, "服务商", "Provider")}
                  <select
                    value={keepProvider}
                    onChange={(event) => setKeepProvider(event.target.value)}
                    className="h-7 rounded-control border border-surface-border bg-surface px-2 text-caption text-foreground"
                  >
                    {PROVIDERS.map((provider) => (
                      <option key={provider} value={provider}>
                        {provider}
                      </option>
                    ))}
                  </select>
                </label>
                <label className="flex min-w-48 flex-1 flex-col gap-1 text-micro text-faint-foreground">
                  {tr(locale, "Keep 条目 ID（不会读取其值）", "Keep entry id (its value is never read)")}
                  <input
                    value={keepEntry}
                    onChange={(event) => setKeepEntry(event.target.value)}
                    placeholder="claude-primary"
                    className="h-7 rounded-control border border-surface-border bg-surface px-2 font-mono text-caption text-foreground"
                  />
                </label>
                <Button
                  onClick={() => void connectKeep()}
                  title={tr(locale, "把同一 Keep 条目作为共享额度池接入", "Link the same Keep entry as one shared quota pool")}
                >
                  <Link2 size={13} />
                  {tr(locale, "关联", "Link")}
                </Button>
              </div>
            </Card>

            {data.subscriptions.length === 0 ? (
              <Card>
                <EmptyState
                  icon={<KeyRound size={20} />}
                  title={tr(locale, "还没有订阅", "No subscription yet")}
                  hint={tr(
                    locale,
                    "用上面的「发现本机登录」接入已登录的 CLI，或关联一个 Keep 条目。撤销只停止新租约。",
                    "Use Discover local logins to connect a signed-in CLI, or link a Keep entry. Revoking stops new leases only.",
                  )}
                />
              </Card>
            ) : (
              <div className="space-y-3">
                {data.subscriptions.map((subscription) => (
                  <SubscriptionCard
                    key={subscription.id}
                    subscription={subscription}
                    busy={busy?.startsWith(`${subscription.id}:`) ? busy.slice(subscription.id.length + 1) : null}
                    onVerify={() => void verify(subscription)}
                    onReauth={() => void reauth(subscription)}
                    onRevoke={() => void revoke(subscription)}
                  />
                ))}
              </div>
            )}
            <p className="px-1 pb-2 text-micro text-faint-foreground">
              {tr(
                locale,
                `采集时间来自零费用的状态接口或 Keep 租约；额度没有官方数字时显示未知。下次探测由页面轮询（每 ${Math.round(POLL_MS / 1000)} 秒）或手动验证触发。`,
                `Collected from zero-cost status interfaces or Keep leases; a quota without an official figure reads unknown. The next probe follows the page poll (every ${Math.round(POLL_MS / 1000)}s) or a manual verify.`,
              )}
            </p>
          </>
        )}
      </div>
    </main>
  );
}
