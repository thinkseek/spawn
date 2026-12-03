// `GET /api/home` (crates/spawn-cli/src/serve/home.rs): Home's one read,
// stale-while-revalidate through api.ts's shared reads (a copy kept from
// the last read shows at once, then the poll refreshes it). The ADT, its
// strict reader and its words are homeModel.ts, which node's test runner
// loads without Vite or fetch. The page-wide ResourceStore singleton in
// appStore.ts owns the actual reads; this module only exposes the URL and
// the synchronous kept-copy peek used for the first paint.

import { peekApi } from "./api.ts";
import { normalizeHome, type Home } from "./homeModel.ts";

export const HOME_URL = "/api/home";

/** The model this page read last, at once (null before the first read, or
 * when the kept copy no longer reads as the ADT). */
export function peekHome(): Home | null {
  try {
    return peekApi(HOME_URL, normalizeHome);
  } catch {
    return null;
  }
}
