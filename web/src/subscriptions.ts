// Read-only subscription & runtime capacity wire model (`GET /api/subscriptions`).
import { peekApi, readApi } from "./api.ts";
import { tr, type Locale } from "./i18n.ts";
import {
  isRecord,
  readBool,
  readMapped,
  readNonNegInt as nonNegInt,
  readNumber,
  readObject,
  readOptionalText,
  readStrings,
  wBool,
  wMapList,
  wObj,
  wStr,
} from "./wire.ts";

export type PoolAvailability = "available" | "unavailable";
export type ChannelGroup = "frontier_core" | "other";
export type BillingTier = "fixed_subscription" | "internal_free" | "payg_api" | "external_key";
export type ChannelState = "active" | "standby_disabled" | "deprecated";
export const SUBSCRIPTIONS_URL = "/api/subscriptions";
export const SUBSCRIPTION_TRAFFIC_URL = "/api/cost?window=24h";

export function maskAccount(raw: string | null): string | null {
  if (!raw) return null;
  const at = raw.indexOf("@");
  if (at > 0) return `${raw.slice(0, 1)}***@${raw.slice(at + 1)}`;
  const chars = Array.from(raw);
  return chars.length <= 3 ? "***" : `${chars.slice(0, 2).join("")}***${chars[chars.length - 1]}`;
}

const safeAccountId = (raw: string): string => (raw.includes("@") ? (maskAccount(raw) ?? "***") : raw);

const readLease = wObj({
  lease_id: "s",
  entry_id: "s",
  provider: "s",
  node: "s",
  session: "s!?",
  route: "s",
  issued_at_ms: "n?",
  expires_at_ms: "n?",
});
const leaseOf = (raw: unknown) =>
  isRecord(raw) && readOptionalText(raw.lease_id) !== null ? readLease(raw) : null;

const keepOf = wObj({
  available: "b",
  reason: "s?",
  node: "s?",
  mode: "s?",
  last_contact_ms: "n?",
  clock_skew_ms: "n?",
  stale: "b",
  leases: wMapList(leaseOf),
});

const readAccountFields = wObj({
  provider: "s",
  billing_kind: wStr("subscription"),
  status: wStr("unavailable"),
  status_reason: "s?",
  pool_id: "s?",
  budget_micro_usd: "n?",
  budget_verified: "b",
  spent_micro_usd: "i+",
  committed_micro_usd: "i+",
  in_flight_reserved_micro_usd: "i+",
  available_micro_usd: "n?",
  updated_at_ms: "n",
});
const accountOf = (raw: unknown) => {
  if (!isRecord(raw)) return null;
  const rawId = readOptionalText(raw.account_id);
  const provider = readOptionalText(raw.provider);
  if (rawId === null || provider === null) return null;
  return { ...readAccountFields(raw), account_id: safeAccountId(rawId), provider };
};

const readPoolFields = wObj({
  id: "s",
  provider: "s",
  kind: "s?",
  source: wStr("unknown"),
  available: "b",
  unavailable_reason: "s?",
  cooldown_until_ms: "n?",
  max_concurrency: "n?",
  max_nodes: "n?",
  counted_once: wBool(true),
  active_nodes: "s[]",
  authorized_nodes: "s[]",
  nodes: "s[]",
  accounts: (v) => readStrings(v).map(safeAccountId),
  billing_kinds: "s[]",
  leases_in_use: "i+",
});
const poolOf = (raw: unknown) => {
  if (!isRecord(raw) || readOptionalText(raw.id) === null) return null;
  const available = readBool(raw.available);
  const fields = readPoolFields(raw);
  const authorized_nodes =
    fields.authorized_nodes.length > 0 || fields.active_nodes.length > 0
      ? fields.authorized_nodes
      : fields.nodes;
  return {
    ...fields,
    authorized_nodes,
    availability: (available && raw.availability === "available"
      ? "available"
      : "unavailable") as PoolAvailability,
  };
};
export type QuotaPool = NonNullable<ReturnType<typeof poolOf>>;

const readLocalQuota = wObj({
  node: "s", engine: "s", profile: "s", family: "s",
  remaining_pct: "n?", five_hour_pct: "n?", weekly_pct: "n?",
  disabled: "b", available: "b", reset_at_ms: "n?",
  five_hour_reset_at_ms: "n?", weekly_reset_at_ms: "n?",
  account_fp: "s?", account_label: "s?", probed_at_ms: "n",
});
const localQuotaOf = (raw: unknown) =>
  isRecord(raw) && readOptionalText(raw.node) !== null && readOptionalText(raw.engine) !== null ? readLocalQuota(raw) : null;
export type LocalQuota = NonNullable<ReturnType<typeof localQuotaOf>>;

const readChannelFields = wObj({
  id: "s",
  provider: "s",
  family: "s",
  label: "s",
  account_fp: "s?",
  shared_nodes: "s[]",
  counted_once: wBool(true),
  active_schedulable: "b",
  weekly_pct: "n?",
  five_hour_pct: "n?",
  weekly_reset_at_ms: "n?",
  five_hour_reset_at_ms: "n?",
  last_probed_ms: "n",
  note: "s?",
});
const channelOf = (raw: unknown) => {
  if (!isRecord(raw) || readOptionalText(raw.id) === null) return null;
  const f = readChannelFields(raw);
  const group: ChannelGroup = raw.group === "frontier_core" ? "frontier_core" : "other";
  const billing_tier: BillingTier =
    raw.billing_tier === "fixed_subscription" ||
    raw.billing_tier === "internal_free" ||
    raw.billing_tier === "payg_api" ||
    raw.billing_tier === "external_key"
      ? raw.billing_tier
      : "fixed_subscription";
  const state: ChannelState =
    raw.state === "active" || raw.state === "standby_disabled" || raw.state === "deprecated"
      ? raw.state
      : "active";
  return { ...f, label: safeAccountId(f.label), group, billing_tier, state };
};
export type UnifiedChannel = NonNullable<ReturnType<typeof channelOf>>;

const readBottleneck = wObj({ id: "s", label: "s", remaining_pct: "n", reset_at_ms: "n?" });
const readSummaryFields = wObj({
  active_weekly_pct: "n?",
  all_weekly_pct: "n?",
  frontier_active_weekly_pct: "n?",
  frontier_all_weekly_pct: "n?",
  other_standby_weekly_pct: "n?",
  other_active_non_pct_count: "i+",
  stale_sources: "s[]",
});
const quotaSummaryOf = (raw: unknown) => {
  if (!isRecord(raw)) return null;
  const bn =
    isRecord(raw.bottleneck) && readOptionalText(raw.bottleneck.id) !== null
      ? (() => {
          const b = readBottleneck(raw.bottleneck);
          return { ...b, label: safeAccountId(b.label) };
        })()
      : null;
  return { ...readSummaryFields(raw), bottleneck: bn };
};

const readPreset = wObj({
  preset_id: "s",
  engine_label: "s",
  model_label: "s",
  profile: "s",
  driver: "s",
  state: wStr("disabled"),
  routing_grade: "s?",
  cost_rank: "i+",
  routable: "b",
  cooling_until_ms: "n?",
});
const presetOf = (raw: unknown) =>
  isRecord(raw) && readOptionalText(raw.preset_id) !== null ? readPreset(raw) : null;

export interface SubscriptionCounts {
  accounts: number;
  pools: number;
  available_pools: number;
  leases_in_use: number;
  presets: number;
  routable_presets: number;
  channels: number;
}

export function normalizeSubscriptions(raw: unknown) {
  if (!isRecord(raw) || !isRecord(raw.keep) || !Array.isArray(raw.pools)) {
    throw new Error("not a valid subscriptions payload");
  }
  const accounts = readMapped(raw.accounts, accountOf);
  const pools = readMapped(raw.pools, poolOf);
  const local_quotas = readMapped(raw.local_quotas, localQuotaOf);
  const presets = readMapped(raw.presets, presetOf);
  const channels = readMapped(raw.channels, channelOf);
  const quota_summary = quotaSummaryOf(raw.quota_summary);
  const keep = keepOf(raw.keep);
  const c = readObject(raw.counts);
  return {
    generated_at_ms: readNumber(raw.generated_at_ms),
    read_only: true as const,
    keep,
    accounts,
    pools,
    local_quotas,
    presets,
    channels,
    quota_summary,
    counts: {
      accounts: nonNegInt(c.accounts, accounts.length),
      pools: nonNegInt(c.pools, pools.length),
      available_pools: nonNegInt(c.available_pools, pools.filter((p) => p.available).length),
      leases_in_use: nonNegInt(c.leases_in_use, keep.leases.length),
      presets: nonNegInt(c.presets, presets.length),
      routable_presets: nonNegInt(c.routable_presets, presets.filter((p) => p.routable).length),
      channels: nonNegInt(c.channels, channels.length),
    } satisfies SubscriptionCounts,
  };
}

export const formatQuotaPct = (pct: number | null): string =>
  pct === null || !Number.isFinite(pct) ? "—" : `${Math.round(pct * 10) / 10}%`;

export const billingTierLabel = (tier: BillingTier, locale: Locale): string =>
  tier === "fixed_subscription"
    ? tr(locale, "固定订阅", "Subscription")
    : tier === "internal_free"
      ? tr(locale, "内部免费", "Internal free")
      : tier === "payg_api"
        ? tr(locale, "按量 API", "PAYG API")
        : tr(locale, "外部 Key", "External key");

export const channelStateLabel = (state: ChannelState, locale: Locale): string =>
  state === "active"
    ? tr(locale, "活跃", "Active")
    : state === "standby_disabled"
      ? tr(locale, "备用停派", "Standby")
      : tr(locale, "已停用", "Deprecated");
export type Subscriptions = ReturnType<typeof normalizeSubscriptions>;

export const fetchSubscriptions = (signal: AbortSignal): Promise<Subscriptions> =>
  readApi(SUBSCRIPTIONS_URL, signal, normalizeSubscriptions);
export const peekSubscriptions = (): Subscriptions | null =>
  peekApi(SUBSCRIPTIONS_URL, normalizeSubscriptions);

export const availabilityText = (
  availability: PoolAvailability,
  reason: string | null,
  locale: Locale,
): string =>
  availability === "available"
    ? tr(locale, "可用", "available")
    : reason
      ? tr(locale, `不可用：${reason}`, `unavailable: ${reason}`)
      : tr(locale, "不可用", "unavailable");

export const availabilityTone = (availability: PoolAvailability): string =>
  availability === "available" ? "text-success" : "text-warning";

export function poolsSummary(pools: readonly QuotaPool[], locale: Locale): string {
  const available = pools.filter((pool) => pool.available).length;
  return tr(
    locale,
    `${pools.length} 个额度池，${available} 个可用`,
    `${pools.length} quota pool${pools.length === 1 ? "" : "s"}, ${available} available`,
  );
}

export const formatMicroUsd = (micros: number | null): string => {
  if (micros === null || !Number.isFinite(micros)) return "—";
  const usd = micros / 1_000_000;
  return usd > 0 && usd < 0.01 ? "<$0.01" : `$${usd.toFixed(2)}`;
};

export interface TrafficRow {
  model: string;
  input: number;
  output: number;
  cache_read: number;
  cache_write: number;
  total_tokens: number;
  usd: number | null;
}

export interface SubscriptionTraffic {
  window: string;
  total_tokens: number;
  input_tokens: number;
  output_tokens: number;
  cache_tokens: number;
  node_usage_tokens: number;
  usd: number;
  models: TrafficRow[];
}

function readTokenSum(raw: unknown) {
  const o = readObject(raw);
  const input = nonNegInt(o.input, 0);
  const output = nonNegInt(o.output, 0);
  const cache_read = nonNegInt(o.cache_read, 0);
  const cache_write = nonNegInt(o.cache_write, 0);
  return {
    input,
    output,
    cache_read,
    cache_write,
    total_tokens: input + output + cache_read + cache_write,
  };
}

export function normalizeSubscriptionTraffic(raw: unknown): SubscriptionTraffic {
  const root = readObject(raw);
  const total = readObject(root.total);
  const tot = readTokenSum(total.tokens);
  const nu = readTokenSum(readObject(readObject(root.node_usage).total).tokens);
  const models: TrafficRow[] = [];
  if (Array.isArray(root.models)) {
    for (const item of root.models) {
      if (!isRecord(item)) continue;
      const model = readOptionalText(item.model);
      if (!model) continue;
      const t = readTokenSum(item.tokens);
      const unpriced = nonNegInt(item.unpriced_tokens, 0);
      const total_tokens = Math.max(t.total_tokens, unpriced);
      if (total_tokens <= 0) continue;
      const usdVal = typeof item.usd === "number" && Number.isFinite(item.usd) ? item.usd : null;
      models.push({ model, ...t, total_tokens, usd: usdVal });
    }
  }
  models.sort((a, b) => b.total_tokens - a.total_tokens || a.model.localeCompare(b.model));
  const total_tokens = Math.max(tot.total_tokens, nonNegInt(total.unpriced_tokens, 0));
  return {
    window: readOptionalText(root.window) ?? "24h",
    total_tokens,
    input_tokens: tot.input,
    output_tokens: tot.output,
    cache_tokens: tot.cache_read + tot.cache_write,
    node_usage_tokens: nu.total_tokens,
    usd: typeof total.usd === "number" && Number.isFinite(total.usd) ? total.usd : 0,
    models: models.slice(0, 8),
  };
}

export const fetchSubscriptionTraffic = (signal: AbortSignal): Promise<SubscriptionTraffic> =>
  readApi(SUBSCRIPTION_TRAFFIC_URL, signal, normalizeSubscriptionTraffic);
export const peekSubscriptionTraffic = (): SubscriptionTraffic | null =>
  peekApi(SUBSCRIPTION_TRAFFIC_URL, normalizeSubscriptionTraffic);

export function formatTokenVolume(tokens: number): string {
  if (!Number.isFinite(tokens) || tokens <= 0) return "0";
  if (tokens >= 1_000_000_000) return `${(tokens / 1_000_000_000).toFixed(2)}B`;
  if (tokens >= 1_000_000) return `${(tokens / 1_000_000).toFixed(2)}M`;
  if (tokens >= 1_000) return `${(tokens / 1_000).toFixed(1)}K`;
  return String(Math.round(tokens));
}

const EXPIRING_SOON_WINDOW_MS = 24 * 3_600_000;
const EXPIRING_SOON_MIN_PCT = 20;

const soonestUpcomingReset = (resets: readonly (number | null | undefined)[], now: number): number | null =>
  resets.reduce<number | null>(
    (best, ms) => (typeof ms === "number" && Number.isFinite(ms) && ms > now && (best === null || ms < best) ? ms : best),
    null,
  );

const isWindowExpiringSoon = (pct: number | null, resetAtMs: number | null, now: number): boolean =>
  pct !== null && Number.isFinite(pct) && pct >= EXPIRING_SOON_MIN_PCT &&
  resetAtMs !== null && Number.isFinite(resetAtMs) && resetAtMs > now && resetAtMs - now < EXPIRING_SOON_WINDOW_MS;

export const isLocalQuotaExpiringSoon = (q: LocalQuota, now: number): boolean =>
  !q.disabled &&
  (isWindowExpiringSoon(q.five_hour_pct ?? q.remaining_pct, q.five_hour_reset_at_ms, now) ||
    isWindowExpiringSoon(q.weekly_pct ?? q.remaining_pct, q.weekly_reset_at_ms, now) ||
    isWindowExpiringSoon(q.remaining_pct, q.reset_at_ms, now));

export const isChannelExpiringSoon = (ch: UnifiedChannel, now: number): boolean =>
  ch.state === "active" &&
  (isWindowExpiringSoon(ch.five_hour_pct ?? ch.weekly_pct, ch.five_hour_reset_at_ms, now) ||
    isWindowExpiringSoon(ch.weekly_pct ?? ch.five_hour_pct, ch.weekly_reset_at_ms, now));

const sortBySoonest = <T,>(items: readonly T[], resetOf: (item: T) => number | null): T[] =>
  items.map((item, idx) => ({ item, idx, at: resetOf(item) ?? Number.POSITIVE_INFINITY })).sort((a, b) => a.at - b.at || a.idx - b.idx).map((e) => e.item);

export const sortLocalQuotasByReset = (quotas: readonly LocalQuota[], now: number): LocalQuota[] =>
  sortBySoonest(quotas, (q) => soonestUpcomingReset([q.reset_at_ms, q.five_hour_reset_at_ms, q.weekly_reset_at_ms], now));

export const sortChannelsByReset = (channels: readonly UnifiedChannel[], now: number): UnifiedChannel[] =>
  sortBySoonest(channels, (ch) => soonestUpcomingReset([ch.five_hour_reset_at_ms, ch.weekly_reset_at_ms], now));
