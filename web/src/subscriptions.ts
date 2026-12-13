/** Read-only subscription & runtime capacity wire model (`GET /api/subscriptions`).
 *
 * Pure module: no React, no DOM, no fetch. Every reader is fail-closed and
 * keeps only the documented non-secret fields below so a page that persists or
 * exports what it decoded can never carry a credential, token, or raw email. */

import type { Locale } from "./i18n.ts";
import { tr } from "./i18n.ts";
import {
  isRecord,
  readBool,
  readList,
  readNumber,
  readObject,
  readOptionalNumber,
  readOptionalText,
  readOptionalTextAny,
  readStrings,
  readText,
} from "./wire.ts";

export type PoolAvailability = "available" | "unavailable";

export interface SubscriptionLease {
  lease_id: string;
  entry_id: string;
  provider: string;
  node: string;
  session: string | null;
  route: string;
  issued_at_ms: number | null;
  expires_at_ms: number | null;
}

export interface KeepSource {
  available: boolean;
  reason: string | null;
  node: string | null;
  mode: string | null;
  last_contact_ms: number | null;
  clock_skew_ms: number | null;
  stale: boolean;
  leases: SubscriptionLease[];
}

export interface BudgetAccount {
  account_id: string;
  provider: string;
  billing_kind: string;
  status: string;
  status_reason: string | null;
  pool_id: string | null;
  budget_micro_usd: number | null;
  budget_verified: boolean;
  spent_micro_usd: number;
  committed_micro_usd: number;
  in_flight_reserved_micro_usd: number;
  available_micro_usd: number | null;
  updated_at_ms: number;
}

export interface QuotaPool {
  id: string;
  provider: string;
  source: string;
  available: boolean;
  availability: PoolAvailability;
  unavailable_reason: string | null;
  counted_once: boolean;
  nodes: string[];
  accounts: string[];
  billing_kinds: string[];
  leases_in_use: number;
}

export interface RoutablePreset {
  preset_id: string;
  engine_label: string;
  model_label: string;
  profile: string;
  driver: string;
  state: string;
  routing_grade: string | null;
  cost_rank: number;
  routable: boolean;
  cooling_until_ms: number | null;
}

export interface SubscriptionCounts {
  accounts: number;
  pools: number;
  available_pools: number;
  leases_in_use: number;
  presets: number;
  routable_presets: number;
}

export interface Subscriptions {
  generated_at_ms: number;
  read_only: true;
  keep: KeepSource;
  accounts: BudgetAccount[];
  pools: QuotaPool[];
  presets: RoutablePreset[];
  counts: SubscriptionCounts;
}

/** Mask an email or raw identifier defensively on the client too. */
export function maskAccount(raw: string | null): string | null {
  if (raw === null || raw === "") return null;
  const at = raw.indexOf("@");
  if (at > 0) return `${raw.slice(0, 1)}***@${raw.slice(at + 1)}`;
  const chars = Array.from(raw);
  if (chars.length <= 3) return "***";
  return `${chars.slice(0, 2).join("")}***${chars[chars.length - 1]}`;
}

function safeAccountId(raw: string): string {
  return raw.includes("@") ? (maskAccount(raw) ?? "***") : raw;
}

function leaseOf(raw: unknown): SubscriptionLease | null {
  if (!isRecord(raw)) return null;
  const lease_id = readOptionalText(raw.lease_id);
  if (lease_id === null) return null;
  return {
    lease_id,
    entry_id: readText(raw.entry_id),
    provider: readText(raw.provider),
    node: readText(raw.node),
    session: readOptionalTextAny(raw.session),
    route: readText(raw.route),
    issued_at_ms: readOptionalNumber(raw.issued_at_ms),
    expires_at_ms: readOptionalNumber(raw.expires_at_ms),
  };
}

function leasesOf(value: unknown): SubscriptionLease[] {
  return readList(value)
    .map(leaseOf)
    .filter((lease): lease is SubscriptionLease => lease !== null);
}

function keepOf(raw: unknown): KeepSource {
  const keep = readObject(raw);
  return {
    available: readBool(keep.available),
    reason: readOptionalText(keep.reason),
    node: readOptionalText(keep.node),
    mode: readOptionalText(keep.mode),
    last_contact_ms: readOptionalNumber(keep.last_contact_ms),
    clock_skew_ms: readOptionalNumber(keep.clock_skew_ms),
    stale: readBool(keep.stale),
    leases: leasesOf(keep.leases),
  };
}

function accountOf(raw: unknown): BudgetAccount | null {
  if (!isRecord(raw)) return null;
  const rawId = readOptionalText(raw.account_id);
  const provider = readOptionalText(raw.provider);
  if (rawId === null || provider === null) return null;
  return {
    account_id: safeAccountId(rawId),
    provider,
    billing_kind: readText(raw.billing_kind, "subscription"),
    status: readText(raw.status, "unavailable"),
    status_reason: readOptionalText(raw.status_reason),
    pool_id: readOptionalText(raw.pool_id),
    budget_micro_usd: readOptionalNumber(raw.budget_micro_usd),
    budget_verified: readBool(raw.budget_verified),
    spent_micro_usd: Math.max(0, Math.trunc(readNumber(raw.spent_micro_usd))),
    committed_micro_usd: Math.max(0, Math.trunc(readNumber(raw.committed_micro_usd))),
    in_flight_reserved_micro_usd: Math.max(0, Math.trunc(readNumber(raw.in_flight_reserved_micro_usd))),
    available_micro_usd: readOptionalNumber(raw.available_micro_usd),
    updated_at_ms: readNumber(raw.updated_at_ms),
  };
}

function poolOf(raw: unknown): QuotaPool | null {
  if (!isRecord(raw)) return null;
  const id = readOptionalText(raw.id);
  if (id === null) return null;
  const available = readBool(raw.available);
  return {
    id,
    provider: readText(raw.provider),
    source: readText(raw.source, "unknown"),
    available,
    availability: available && raw.availability === "available" ? "available" : "unavailable",
    unavailable_reason: readOptionalText(raw.unavailable_reason),
    counted_once: raw.counted_once === undefined ? true : readBool(raw.counted_once),
    nodes: readStrings(raw.nodes),
    accounts: readStrings(raw.accounts).map(safeAccountId),
    billing_kinds: readStrings(raw.billing_kinds),
    leases_in_use: Math.max(0, Math.trunc(readNumber(raw.leases_in_use))),
  };
}

function presetOf(raw: unknown): RoutablePreset | null {
  if (!isRecord(raw)) return null;
  const preset_id = readOptionalText(raw.preset_id);
  if (preset_id === null) return null;
  return {
    preset_id,
    engine_label: readText(raw.engine_label),
    model_label: readText(raw.model_label),
    profile: readText(raw.profile),
    driver: readText(raw.driver),
    state: readText(raw.state, "disabled"),
    routing_grade: readOptionalText(raw.routing_grade),
    cost_rank: Math.max(0, Math.trunc(readNumber(raw.cost_rank))),
    routable: readBool(raw.routable),
    cooling_until_ms: readOptionalNumber(raw.cooling_until_ms),
  };
}

/** Decode `GET /api/subscriptions`, keeping only documented non-secret fields. */
export function normalizeSubscriptions(raw: unknown): Subscriptions {
  if (!isRecord(raw) || !isRecord(raw.keep) || !Array.isArray(raw.pools)) {
    throw new Error("not a valid subscriptions payload");
  }
  const accounts = readList(raw.accounts)
    .map(accountOf)
    .filter((entry): entry is BudgetAccount => entry !== null);
  const pools = readList(raw.pools)
    .map(poolOf)
    .filter((entry): entry is QuotaPool => entry !== null);
  const presets = readList(raw.presets)
    .map(presetOf)
    .filter((entry): entry is RoutablePreset => entry !== null);
  const keep = keepOf(raw.keep);
  const counts = readObject(raw.counts);
  return {
    generated_at_ms: readNumber(raw.generated_at_ms),
    read_only: true,
    keep,
    accounts,
    pools,
    presets,
    counts: {
      accounts: Math.max(0, Math.trunc(readNumber(counts.accounts, accounts.length))),
      pools: Math.max(0, Math.trunc(readNumber(counts.pools, pools.length))),
      available_pools: Math.max(
        0,
        Math.trunc(readNumber(counts.available_pools, pools.filter((p) => p.available).length)),
      ),
      leases_in_use: Math.max(0, Math.trunc(readNumber(counts.leases_in_use, keep.leases.length))),
      presets: Math.max(0, Math.trunc(readNumber(counts.presets, presets.length))),
      routable_presets: Math.max(
        0,
        Math.trunc(readNumber(counts.routable_presets, presets.filter((p) => p.routable).length)),
      ),
    },
  };
}

export function availabilityText(
  availability: PoolAvailability,
  reason: string | null,
  locale: Locale,
): string {
  if (availability === "available") return tr(locale, "可用", "available");
  return reason
    ? tr(locale, `不可用：${reason}`, `unavailable: ${reason}`)
    : tr(locale, "不可用", "unavailable");
}

export function availabilityTone(availability: PoolAvailability): string {
  return availability === "available" ? "text-success" : "text-warning";
}

export function poolsSummary(pools: readonly QuotaPool[], locale: Locale): string {
  const available = pools.filter((pool) => pool.available).length;
  return tr(
    locale,
    `${pools.length} 个额度池，${available} 个可用`,
    `${pools.length} quota pool${pools.length === 1 ? "" : "s"}, ${available} available`,
  );
}

export function formatMicroUsd(micros: number | null): string {
  if (micros === null || !Number.isFinite(micros)) return "—";
  const usd = micros / 1_000_000;
  return `$${usd.toFixed(2)}`;
}

export const SUBSCRIPTIONS_URL = "/api/subscriptions";
