/** The subscription center's reads and writes (issue #732). The page's
 * GETs go through `readApi` (ETag and snapshot rules shared by every
 * board); its POSTs are the only writes, and each answers the HTTP status
 * and JSON body, never a credential. */

import { apiHeaders, readApi, reportUnauthorizedStatus } from "./api";
import {
  CONNECT_URL,
  DISCOVER_URL,
  SUBSCRIPTIONS_URL,
  normalizeCandidates,
  normalizeSubscriptions,
  subscriptionActionUrl,
  type SubscriptionCandidate,
  type Subscriptions,
} from "./subscriptions.ts";

/** A POST's outcome: the error text, or null when it succeeded. */
export interface SubscriptionPost {
  error: string | null;
}

/** A POST's raw answer, narrowed to [`SubscriptionPost`] by every caller. */
interface RawPost extends SubscriptionPost {
  status: number | null;
  body: unknown;
}

/** `GET /api/subscriptions`. */
export function fetchSubscriptions(signal: AbortSignal): Promise<Subscriptions> {
  return readApi(SUBSCRIPTIONS_URL, signal, normalizeSubscriptions);
}

/** The error text of a refused POST, or null. */
export function postError(body: unknown, status: number | null): string | null {
  if (status === null) return "the server was not reached";
  if (status >= 200 && status < 300) return null;
  if (body !== null && typeof body === "object" && "error" in body) {
    const error = (body as { error?: unknown }).error;
    if (typeof error === "string" && error.trim() !== "") return error;
  }
  if (status === 401) return "not signed in";
  if (status === 403) return "this session may not change subscriptions";
  return `HTTP ${status}`;
}

async function post(url: string, body: Record<string, unknown>, signal?: AbortSignal): Promise<RawPost> {
  let response: Response;
  try {
    response = await fetch(url, {
      method: "POST",
      credentials: "same-origin",
      signal,
      cache: "no-store",
      headers: { ...apiHeaders(), "Content-Type": "application/json" },
      body: JSON.stringify(body),
    });
  } catch (cause) {
    if (cause instanceof DOMException && cause.name === "AbortError") throw cause;
    return { status: null, body: null, error: "the server was not reached" };
  }
  reportUnauthorizedStatus(response.status);
  let answer: unknown = null;
  try {
    answer = await response.json();
  } catch {
    // Not JSON: the status says enough.
  }
  return { status: response.status, body: answer, error: postError(answer, response.status) };
}

/** The engines' own zero-cost login statuses. */
export async function discoverSubscriptions(signal?: AbortSignal): Promise<{
  candidates: SubscriptionCandidate[];
  error: string | null;
}> {
  const answer = await post(DISCOVER_URL, {}, signal);
  return {
    candidates:
      answer.error === null ? normalizeCandidates(answer.body) : [],
    error: answer.error,
  };
}

/** Connect one discovered candidate (`<provider>:cli:<engine>`). */
export function connectCandidate(
  candidateId: string,
  presets: string[],
  signal?: AbortSignal,
): Promise<SubscriptionPost> {
  return post(
    CONNECT_URL,
    {
      candidate_id: candidateId,
      ...(presets.length > 0 ? { presets } : {}),
    },
    signal,
  );
}

/** Link one Keep entry as a shared pool, without copying a credential. */
export function connectKeepEntry(
  provider: string,
  entryId: string,
  presets: string[],
  signal?: AbortSignal,
): Promise<SubscriptionPost> {
  return post(
    CONNECT_URL,
    {
      provider,
      source: "keep",
      entry_id: entryId,
      ...(presets.length > 0 ? { presets } : {}),
    },
    signal,
  );
}

/** Verify with the supported zero-cost interface. */
export function verifySubscription(id: string, signal?: AbortSignal): Promise<SubscriptionPost> {
  return post(subscriptionActionUrl(id, "verify"), { probe: "status" }, signal);
}

/** Ask for the engine's own sign-in; Spawn runs nothing for the person. */
export function reauthSubscription(id: string, signal?: AbortSignal): Promise<SubscriptionPost> {
  return post(subscriptionActionUrl(id, "reauth"), {}, signal);
}

/** Stop new leases; the answer names when the held ones end. */
export function revokeSubscription(id: string, signal?: AbortSignal): Promise<SubscriptionPost> {
  return post(subscriptionActionUrl(id, "revoke"), { confirm: true }, signal);
}
