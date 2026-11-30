// The Feature map's reads (`/api/features`, `/api/features/truth`). Its own
// module, so the read model in features.ts stays pure for node's test runner.

import { peekApi, readApi } from "./api.ts";
import {
  parseFeatureTruthResponse,
  truthUrl,
  type FeatureTruthResponse,
} from "./featureCoverage.ts";
import { normalizeFeatureMap, type FeatureMap } from "./features.ts";

/** GET /api/features: every open objective mission's capability map. */
export async function fetchFeatureMap(signal: AbortSignal): Promise<FeatureMap> {
  return readApi("/api/features", signal, normalizeFeatureMap);
}

/** The map this page read last, at once (null before the first read). */
export function peekFeatureMap(): FeatureMap | null {
  return peekApi("/api/features", normalizeFeatureMap);
}

/** The truth enrichment this page read last for `mission`, at once. */
export function peekFeatureTruth(mission: number | null): FeatureTruthResponse | null {
  return peekApi(truthUrl({ mission }), parseFeatureTruthResponse);
}

/** GET /api/features/truth (optional read-only enrichment for `#/features`):
 * returns `null` if the endpoint is unavailable or unsupported so existing
 * feature map views keep rendering without interruption. */
export async function fetchOptionalFeatureTruth(
  signal: AbortSignal,
  mission: number | null = null,
): Promise<FeatureTruthResponse | null> {
  try {
    return await readApi(truthUrl({ mission }), signal, parseFeatureTruthResponse);
  } catch (cause) {
    if (cause instanceof DOMException && cause.name === "AbortError") throw cause;
    return null;
  }
}

/** The map's read of `/api/features/truth`: the report, or why there is
 * none. An unavailable report is said on the page, never dropped. */
export type TruthRead =
  | { kind: "loaded"; truth: FeatureTruthResponse }
  | { kind: "unavailable"; reason: string };

/** GET /api/features/truth (read-only enrichment for `#/features`): the
 * map keeps rendering without it, and says why it is missing. An abort is
 * rethrown, not a reason. */
export async function readFeatureTruth(
  signal: AbortSignal,
  mission: number | null = null,
  read: typeof readApi = readApi,
): Promise<TruthRead> {
  try {
    return { kind: "loaded", truth: await read(truthUrl({ mission }), signal, parseFeatureTruthResponse) };
  } catch (cause) {
    if (cause instanceof DOMException && cause.name === "AbortError") throw cause;
    return { kind: "unavailable", reason: cause instanceof Error ? cause.message : String(cause) };
  }
}
