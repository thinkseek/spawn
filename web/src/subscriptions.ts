/** The subscription center's wire model (issue #732): accounts Spawn may
 * spend on, the shared quota pools they belong to, and the leases actually
 * in use.
 *
 * Pure module: no React, no DOM, no fetch. Every reader is fail-closed and
 * keeps only the fields below, so a page that persists or exports what it
 * decoded can never carry a credential, token or raw account identifier
 * even if a server answered with one. */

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

export type Availability = "available" | "unavailable" | "unknown" | "expired";
export type SlotCheck = "ok" | "full" | "over_capacity" | "unknown";
export type QuotaSource = "unknown" | "cli-status" | "keep";
export type QuotaStatus = "unknown" | "expired" | "stale";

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

export interface SubscriptionQuota {
  source: QuotaSource;
  status: QuotaStatus;
  /** Never a number without an official source: null means unknown. */
  available: boolean | null;
  observed_at_ms: number | null;
  next_probe_at_ms: number | null;
  detail: string | null;
}

export interface SubscriptionSlots {
  in_use: number;
  limit: number | null;
  check: SlotCheck;
}

export interface Subscription {
  id: string;
  provider: string;
  source: "cli" | "keep";
  auth_method: string;
  engine: string | null;
  label: string;
  /** Already masked by the server; never a raw identifier. */
  account: string | null;
  identity: "known" | "unknown";
  plan: string | null;
  allowed_models: string[];
  presets: string[];
  pool_id: string;
  shared_pool: boolean;
  node: string | null;
  state: "active" | "revoked" | "reauth_required";
  availability: Availability;
  unavailable_reason: string | null;
  quota: SubscriptionQuota;
  slots: SubscriptionSlots;
  leases: SubscriptionLease[];
  observed_at_ms: number | null;
  next_probe_at_ms: number | null;
  created_at_ms: number;
  updated_at_ms: number;
  revoked_at_ms: number | null;
}

export interface QuotaPool {
  id: string;
  provider: string;
  available: boolean;
  availability: Availability;
  unavailable_reason: string | null;
  counted_once: boolean;
  presets: string[];
  subscriptions: string[];
  nodes: string[];
  slots: SubscriptionSlots;
}

export interface CliInterface {
  engine: string;
  provider: string;
  title: string;
  status: string;
  paid: boolean;
  sign_in: string;
}

export interface KeepSource {
  available: boolean;
  reason: string | null;
  node: string | null;
  last_contact_ms: number | null;
  clock_skew_ms: number | null;
  stale: boolean;
  leases: SubscriptionLease[];
}

export interface SubscriptionCandidate {
  id: string;
  engine: string;
  provider: string;
  logged_in: boolean;
  paid: boolean;
  auth_method: string | null;
  account: string | null;
  plan: string | null;
  expires_at_ms: number | null;
  detail: string | null;
  sign_in: string;
}

export interface SubscriptionCounts {
  subscriptions: number;
  pools: number;
  available_pools: number;
  leases_in_use: number;
}

export interface Subscriptions {
  generated_at_ms: number;
  storage: { durable: boolean; error: string | null };
  keep: KeepSource;
  cli: CliInterface[];
  subscriptions: Subscription[];
  pools: QuotaPool[];
  counts: SubscriptionCounts;
  keep_node: string | null;
}

/** A masked account, applied again on the page so a server that sent a raw
 * identifier cannot leave one in the decoded object, storage or an export.
 * Idempotent for the server's own masks (`a***@example.com`). */
export function maskAccount(raw: string | null): string | null {
  if (raw === null || raw === "") return null;
  const at = raw.indexOf("@");
  if (at > 0) return `${raw.slice(0, 1)}***@${raw.slice(at + 1)}`;
  const chars = Array.from(raw);
  if (chars.length <= 3) return "***";
  return `${chars.slice(0, 2).join("")}***${chars[chars.length - 1]}`;
}

function availabilityOf(value: unknown): Availability {
  return value === "available" || value === "unavailable" || value === "expired"
    ? value
    : "unknown";
}

function slotCheckOf(value: unknown): SlotCheck {
  return value === "ok" || value === "full" || value === "over_capacity" ? value : "unknown";
}

function quotaSourceOf(value: unknown): QuotaSource {
  return value === "cli-status" || value === "keep" ? value : "unknown";
}

function quotaStatusOf(value: unknown): QuotaStatus {
  return value === "expired" || value === "stale" ? value : "unknown";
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

function quotaOf(raw: unknown): SubscriptionQuota {
  const quota = readObject(raw);
  return {
    source: quotaSourceOf(quota.source),
    status: quotaStatusOf(quota.status),
    available:
      quota.available === true ? true : quota.available === false ? false : null,
    observed_at_ms: readOptionalNumber(quota.observed_at_ms),
    next_probe_at_ms: readOptionalNumber(quota.next_probe_at_ms),
    detail: readOptionalText(quota.detail),
  };
}

function slotsOf(raw: unknown): SubscriptionSlots {
  const slots = readObject(raw);
  return {
    in_use: Math.max(0, Math.trunc(readNumber(slots.in_use))),
    limit: readOptionalNumber(slots.limit),
    check: slotCheckOf(slots.check),
  };
}

function subscriptionOf(raw: unknown): Subscription | null {
  if (!isRecord(raw)) return null;
  const id = readOptionalText(raw.id);
  const provider = readOptionalText(raw.provider);
  if (id === null || provider === null) return null;
  const source = raw.source === "keep" ? "keep" : "cli";
  const state =
    raw.state === "revoked" || raw.state === "reauth_required" ? raw.state : "active";
  return {
    id,
    provider,
    source,
    auth_method: readText(raw.auth_method),
    engine: readOptionalText(raw.engine),
    label: readText(raw.label, id),
    account: maskAccount(readOptionalText(raw.account)),
    identity: raw.identity === "known" ? "known" : "unknown",
    plan: readOptionalText(raw.plan),
    allowed_models: readStrings(raw.allowed_models),
    presets: readStrings(raw.presets),
    pool_id: readText(raw.pool_id, id),
    shared_pool: readBool(raw.shared_pool),
    node: readOptionalText(raw.node),
    state,
    availability: availabilityOf(raw.availability),
    unavailable_reason: readOptionalText(raw.unavailable_reason),
    quota: quotaOf(raw.quota),
    slots: slotsOf(raw.slots),
    leases: leasesOf(raw.leases),
    observed_at_ms: readOptionalNumber(raw.observed_at_ms),
    next_probe_at_ms: readOptionalNumber(raw.next_probe_at_ms),
    created_at_ms: readNumber(raw.created_at_ms),
    updated_at_ms: readNumber(raw.updated_at_ms),
    revoked_at_ms: readOptionalNumber(raw.revoked_at_ms),
  };
}

function poolOf(raw: unknown): QuotaPool | null {
  if (!isRecord(raw)) return null;
  const id = readOptionalText(raw.id);
  if (id === null) return null;
  return {
    id,
    provider: readText(raw.provider),
    available: readBool(raw.available),
    availability: availabilityOf(raw.availability),
    unavailable_reason: readOptionalText(raw.unavailable_reason),
    counted_once: readBool(raw.counted_once),
    presets: readStrings(raw.presets),
    subscriptions: readStrings(raw.subscriptions),
    nodes: readStrings(raw.nodes),
    slots: slotsOf(raw.slots),
  };
}

function keepOf(raw: unknown): KeepSource {
  const keep = readObject(raw);
  return {
    available: readBool(keep.available),
    reason: readOptionalText(keep.reason),
    node: readOptionalText(keep.node),
    last_contact_ms: readOptionalNumber(keep.last_contact_ms),
    clock_skew_ms: readOptionalNumber(keep.clock_skew_ms),
    stale: readBool(keep.stale),
    leases: leasesOf(keep.leases),
  };
}

function cliOf(raw: unknown): CliInterface[] {
  const cli = readObject(raw);
  return readList(cli.interfaces)
    .filter(isRecord)
    .filter((row) => typeof row.engine === "string" && typeof row.provider === "string")
    .map((row) => ({
      engine: readText(row.engine),
      provider: readText(row.provider),
      title: readText(row.title, readText(row.engine)),
      status: readText(row.status, "unknown"),
      paid: readBool(row.paid),
      sign_in: readText(row.sign_in),
    }));
}

/** Decode `GET /api/subscriptions`, keeping only the fields above. A shape
 * without the two lists is refused rather than shown as empty. */
export function normalizeSubscriptions(raw: unknown): Subscriptions {
  if (!isRecord(raw) || !Array.isArray(raw.subscriptions) || !Array.isArray(raw.pools)) {
    throw new Error("not a valid subscriptions payload");
  }
  const counts = readObject(raw.counts);
  const storage = readObject(raw.storage);
  const sources = readObject(raw.sources);
  return {
    generated_at_ms: readNumber(raw.generated_at_ms),
    storage: {
      durable: readBool(storage.durable),
      error: readOptionalText(storage.error),
    },
    keep: keepOf(sources.keep),
    cli: cliOf(sources.cli),
    subscriptions: readList(raw.subscriptions)
      .map(subscriptionOf)
      .filter((subscription): subscription is Subscription => subscription !== null),
    pools: readList(raw.pools)
      .map(poolOf)
      .filter((pool): pool is QuotaPool => pool !== null),
    counts: {
      subscriptions: Math.max(0, Math.trunc(readNumber(counts.subscriptions))),
      pools: Math.max(0, Math.trunc(readNumber(counts.pools))),
      available_pools: Math.max(0, Math.trunc(readNumber(counts.available_pools))),
      leases_in_use: Math.max(0, Math.trunc(readNumber(counts.leases_in_use))),
    },
    keep_node: readOptionalText(raw.keep_node),
  };
}

/** Decode `POST /api/subscriptions/discover`. */
export function normalizeCandidates(raw: unknown): SubscriptionCandidate[] {
  const body = readObject(raw);
  return readList(body.candidates)
    .filter(isRecord)
    .filter((row) => typeof row.id === "string")
    .map((row) => ({
      id: readText(row.id),
      engine: readText(row.engine),
      provider: readText(row.provider),
      logged_in: readBool(row.logged_in),
      paid: readBool(row.paid),
      auth_method: readOptionalText(row.auth_method),
      account: maskAccount(readOptionalText(row.account)),
      plan: readOptionalText(row.plan),
      expires_at_ms: readOptionalNumber(row.expires_at_ms),
      detail: readOptionalText(row.detail),
      sign_in: readText(row.sign_in),
    }));
}

/** "available", "unavailable", or why it is not known, in the page's
 * language. */
export function availabilityText(
  availability: Availability,
  reason: string | null,
  locale: Locale,
): string {
  if (availability === "available") return tr(locale, "可用", "available");
  if (availability === "expired") return tr(locale, "已过期", "expired");
  if (availability === "unknown") {
    return reason
      ? tr(locale, `未知：${reason}`, `unknown: ${reason}`)
      : tr(locale, "未知", "unknown");
  }
  return reason
    ? tr(locale, `不可用：${reason}`, `unavailable: ${reason}`)
    : tr(locale, "不可用", "unavailable");
}

/** The tone class for an availability. */
export function availabilityTone(availability: Availability): string {
  return availability === "available"
    ? "text-success"
    : availability === "unknown"
      ? "text-warning"
      : "text-danger";
}

/** What a quota's source is, in the page's language. */
export function quotaSourceText(source: QuotaSource, locale: Locale): string {
  if (source === "cli-status") return tr(locale, "CLI 登录状态", "CLI login status");
  if (source === "keep") return tr(locale, "Keep 租约", "Keep lease");
  return tr(locale, "无官方额度接口", "no official quota interface");
}

/** The quota line: never a made-up number. */
export function quotaText(quota: SubscriptionQuota, locale: Locale): string {
  if (quota.status === "expired") return tr(locale, "额度已过期", "quota expired");
  if (quota.available !== null) {
    return quota.available ? tr(locale, "有可用额度", "quota available") : tr(locale, "无可用额度", "no quota");
  }
  return tr(locale, "额度未知", "quota unknown");
}

/** The concurrency line, including the slot check. */
export function slotsText(slots: SubscriptionSlots, locale: Locale): string {
  const used = slots.limit === null ? `${slots.in_use}` : `${slots.in_use}/${slots.limit}`;
  if (slots.check === "over_capacity") {
    return tr(locale, `并发 ${used}（超出授权槽）`, `${used} in use (over the granted slots)`);
  }
  if (slots.check === "full") return tr(locale, `并发 ${used}（已满）`, `${used} in use (full)`);
  if (slots.check === "ok") return tr(locale, `并发 ${used}`, `${used} in use`);
  if (slots.limit !== null) {
    return tr(locale, `并发 ${used}（未观测）`, `${used} in use (not observed)`);
  }
  return tr(locale, `并发 ${used}（上限未知）`, `${used} in use (limit unknown)`);
}

/** "2 presets on one pool count once": the pool summary. */
export function poolsSummary(pools: QuotaPool[], locale: Locale): string {
  const available = pools.filter((pool) => pool.available).length;
  const shared = pools.filter((pool) => pool.counted_once && pool.subscriptions.length > 1).length;
  return tr(
    locale,
    `${pools.length} 个额度池，${available} 个可用${shared > 0 ? `（${shared} 个池被多个预设共享，只计一份）` : ""}`,
    `${pools.length} quota pools, ${available} available${
      shared > 0 ? ` (${shared} shared by several presets, counted once)` : ""
    }`,
  );
}

/** "pool X is shared by these presets and counted once". */
export function sharedPoolText(pool: QuotaPool, locale: Locale): string {
  if (!pool.counted_once || pool.subscriptions.length <= 1) return "";
  return tr(
    locale,
    `同一额度池的 ${pool.subscriptions.length} 个订阅只计一份可用额度`,
    `${pool.subscriptions.length} subscriptions on this one pool count once`,
  );
}

/** How long until the next zero-cost probe, in the page's language. */
export function nextProbeText(
  nextProbeAtMs: number | null,
  now: number,
  locale: Locale,
): string {
  if (nextProbeAtMs === null || !Number.isFinite(nextProbeAtMs)) {
    return tr(locale, "验证一次以采集", "verify to collect");
  }
  const seconds = Math.max(0, Math.round((nextProbeAtMs - now) / 1000));
  if (seconds === 0) return tr(locale, "现在", "now");
  if (seconds < 60) return tr(locale, `${seconds} 秒后`, `in ${seconds}s`);
  const minutes = Math.round(seconds / 60);
  return tr(locale, `${minutes} 分钟后`, `in ${minutes}m`);
}

/** The account line: a masked account, or honestly unknown. */
export function accountText(subscription: Subscription, locale: Locale): string {
  if (subscription.account) return subscription.account;
  return subscription.identity === "unknown"
    ? tr(locale, "账号未知", "account unknown")
    : tr(locale, "未提供账号", "account not given");
}

/** The plan line: never a made-up plan. */
export function planText(plan: string | null, locale: Locale): string {
  return plan ?? tr(locale, "未知", "unknown");
}

/** The allowed-model line: never a made-up list. */
export function modelsText(models: string[], locale: Locale): string {
  return models.length > 0
    ? models.join(", ")
    : tr(locale, "未知（未探测官方清单）", "unknown (no official list probed)");
}

/** The endpoints the page posts to. */
export const SUBSCRIPTIONS_URL = "/api/subscriptions";
export const CONNECT_URL = "/api/subscriptions/connect";
export const DISCOVER_URL = "/api/subscriptions/discover";
export function subscriptionActionUrl(id: string, action: "verify" | "reauth" | "revoke"): string {
  return `/api/subscriptions/${encodeURIComponent(id)}/${action}`;
}
