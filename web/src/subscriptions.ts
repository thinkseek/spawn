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
export const SUBSCRIPTIONS_URL = "/api/subscriptions";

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
  source: wStr("unknown"),
  available: "b",
  unavailable_reason: "s?",
  counted_once: wBool(true),
  nodes: "s[]",
  accounts: (v) => readStrings(v).map(safeAccountId),
  billing_kinds: "s[]",
  leases_in_use: "i+",
});
const poolOf = (raw: unknown) => {
  if (!isRecord(raw) || readOptionalText(raw.id) === null) return null;
  const available = readBool(raw.available);
  return {
    ...readPoolFields(raw),
    availability: (available && raw.availability === "available"
      ? "available"
      : "unavailable") as PoolAvailability,
  };
};
export type QuotaPool = NonNullable<ReturnType<typeof poolOf>>;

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
}

export function normalizeSubscriptions(raw: unknown) {
  if (!isRecord(raw) || !isRecord(raw.keep) || !Array.isArray(raw.pools)) {
    throw new Error("not a valid subscriptions payload");
  }
  const accounts = readMapped(raw.accounts, accountOf);
  const pools = readMapped(raw.pools, poolOf);
  const presets = readMapped(raw.presets, presetOf);
  const keep = keepOf(raw.keep);
  const c = readObject(raw.counts);
  return {
    generated_at_ms: readNumber(raw.generated_at_ms),
    read_only: true as const,
    keep,
    accounts,
    pools,
    presets,
    counts: {
      accounts: nonNegInt(c.accounts, accounts.length),
      pools: nonNegInt(c.pools, pools.length),
      available_pools: nonNegInt(c.available_pools, pools.filter((p) => p.available).length),
      leases_in_use: nonNegInt(c.leases_in_use, keep.leases.length),
      presets: nonNegInt(c.presets, presets.length),
      routable_presets: nonNegInt(c.routable_presets, presets.filter((p) => p.routable).length),
    } satisfies SubscriptionCounts,
  };
}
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

export const formatMicroUsd = (micros: number | null): string =>
  micros === null || !Number.isFinite(micros) ? "—" : `$${(micros / 1_000_000).toFixed(2)}`;
