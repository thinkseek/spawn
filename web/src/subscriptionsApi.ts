/** Read-only client for `GET /api/subscriptions` (no fake writes). */

import { peekApi, readApi } from "./api";
import {
  SUBSCRIPTIONS_URL,
  normalizeSubscriptions,
  type Subscriptions,
} from "./subscriptions.ts";

/** `GET /api/subscriptions`: live Keep status/leases, budget accounts, pools, and presets. */
export function fetchSubscriptions(signal: AbortSignal): Promise<Subscriptions> {
  return readApi(SUBSCRIPTIONS_URL, signal, normalizeSubscriptions);
}

/** Latest in-memory cached snapshot (never written to browser storage). */
export function peekSubscriptions(): Subscriptions | null {
  return peekApi(SUBSCRIPTIONS_URL, normalizeSubscriptions);
}
