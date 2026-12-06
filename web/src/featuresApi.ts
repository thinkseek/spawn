// The Feature map's reads (`/api/features`, `/api/features/truth`). Its own
// module, so the read model in features.ts stays pure for node's test runner.

import { peekApi, readApi } from "./api.ts";
import {
  parseFeatureTruthResponse,
  truthUrl,
  type FeatureTruthResponse,
} from "./featureCoverage.ts";
import { normalizeFeatureMap, type FeatureMap, type FeatureMission } from "./features.ts";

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
 * none. An unavailable report is said on the page, never dropped.
 * `unsupported` means the active mission is a non-code objectives mission
 * (`truth_supported === false`, e.g. Mission #2 Media): there is no
 * registry the truth route can read, so no request is made and the view
 * renders the clean non-code state instead of a 400 `no_features_registry`. */
export type TruthRead =
  | { kind: "loaded"; truth: FeatureTruthResponse }
  | { kind: "unavailable"; reason: string }
  | { kind: "unsupported"; reason: string };

/** A {@link TruthRead} slot keyed by the mission it was read for. The
 * Feature map keeps one slot and derives the visible read for the active
 * mission through {@link visibleTruthRead}; switching to an uncached
 * mission re-keys the slot with no read yet, so the previous mission's
 * banner and report can never paint under the new mission while its read
 * is in flight. `missionId: null` is the page-wide (all-missions) read. */
export interface KeyedTruthRead {
  missionId: number | null;
  read: TruthRead | null;
}

/** The initial slot: no mission has a truth read yet. */
export const EMPTY_KEYED_TRUTH: KeyedTruthRead = { missionId: null, read: null };

/** Key a truth read — or the absence of one while a fetch is in flight —
 * to the mission it belongs to. */
export function keyedTruthForMission(
  missionId: number | null,
  read: TruthRead | null,
): KeyedTruthRead {
  return { missionId, read };
}

/** The read visible for `missionId`: `null` unless the slot is keyed to
 * exactly that mission. A slot left over from another mission, or the
 * empty slot, yields `null`, which clears the stale banner/report. */
export function visibleTruthRead(
  keyed: KeyedTruthRead,
  missionId: number | null,
): TruthRead | null {
  return keyed.missionId === missionId ? keyed.read : null;
}

/** Whether the slot holds a settled read (loaded or unavailable) for
 * `missionId`. A peek-hydrated loaded read is settled immediately; a fetch
 * still in flight leaves `read` null and reports false. */
export function keyedTruthSettled(
  keyed: KeyedTruthRead,
  missionId: number | null,
): boolean {
  return keyed.missionId === missionId && keyed.read !== null;
}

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

/** Load the truth enrichment for the active mission, honouring the closed
 *  `truth_supported` contract. A non-code mission (`truth_supported === false`)
 *  resolves to `unsupported` WITHOUT issuing any `/api/features/truth` request,
 *  so Mission #2's missing registry never produces the red
 *  `400 no_features_registry` note. Legacy payloads omit the flag and are
 *  treated as supported (the normalizer defaults it to true). */
export async function loadMissionTruth(
  signal: AbortSignal,
  mission: Pick<FeatureMission, "id" | "truth_supported"> | null,
  read: typeof readFeatureTruth = readFeatureTruth,
): Promise<TruthRead> {
  if (mission && mission.truth_supported === false) {
    return {
      kind: "unsupported",
      reason: "mission has no code feature registry (truth_supported=false)",
    };
  }
  return read(signal, mission?.id ?? null);
}
