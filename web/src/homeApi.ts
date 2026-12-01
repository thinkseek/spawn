// `GET /api/home` (crates/spawn-cli/src/serve/home.rs): Home's one read,
// stale-while-revalidate through api.ts's shared reads (a copy kept from
// the last read shows at once, then the poll refreshes it). The ADT, its
// strict reader and its words are homeModel.ts, which node's test runner
// loads without Vite or fetch.

import { peekApi, readApi } from "./api";
import { normalizeHome, type Home } from "./homeModel.ts";

export const HOME_URL = "/api/home";

/** Read Home's model now. */
export async function fetchHome(signal: AbortSignal): Promise<Home> {
  return readApi(HOME_URL, signal, normalizeHome);
}

/** The model this page read last, at once (null before the first read, or
 * when the kept copy no longer reads as the ADT). */
export function peekHome(): Home | null {
  try {
    return peekApi(HOME_URL, normalizeHome);
  } catch {
    return null;
  }
}
