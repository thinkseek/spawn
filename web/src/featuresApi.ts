import { peekApi, readApi } from "./api.ts";
import { parseFeatureTruthResponse, truthUrl, type FeatureTruthResponse } from "./featureCoverage.ts";
import { normalizeFeatureMap, type FeatureMap, type FeatureMission } from "./features.ts";

export async function fetchFeatureMap(signal: AbortSignal): Promise<FeatureMap> {
  return readApi("/api/features", signal, normalizeFeatureMap);
}

export function peekFeatureMap(): FeatureMap | null {
  return peekApi("/api/features", normalizeFeatureMap);
}

export function peekFeatureTruth(mission: number | null): FeatureTruthResponse | null {
  return peekApi(truthUrl({ mission }), parseFeatureTruthResponse);
}

export type TruthRead =
  | { kind: "loaded"; truth: FeatureTruthResponse }
  | { kind: "unavailable"; reason: string }
  | { kind: "unsupported"; reason: string };

export interface KeyedTruthRead {
  missionId: number | null;
  read: TruthRead | null;
}

export const EMPTY_KEYED_TRUTH: KeyedTruthRead = { missionId: null, read: null };

export function keyedTruthForMission(missionId: number | null, read: TruthRead | null): KeyedTruthRead {
  return { missionId, read };
}

export function visibleTruthRead(keyed: KeyedTruthRead, missionId: number | null): TruthRead | null {
  return keyed.missionId === missionId ? keyed.read : null;
}

export async function readFeatureTruth(
  signal: AbortSignal,
  mission: number | null = null,
  read: typeof readApi = readApi,
): Promise<TruthRead> {
  try {
    return {
      kind: "loaded",
      truth: await read(truthUrl({ mission }), signal, parseFeatureTruthResponse),
    };
  } catch (cause) {
    if (cause instanceof DOMException && cause.name === "AbortError") throw cause;
    return { kind: "unavailable", reason: cause instanceof Error ? cause.message : String(cause) };
  }
}

export async function loadMissionTruth(
  signal: AbortSignal,
  mission: Pick<FeatureMission, "id" | "truth_supported"> | null,
  read: typeof readFeatureTruth = readFeatureTruth,
): Promise<TruthRead> {
  if (mission && mission.truth_supported === false) {
    return { kind: "unsupported", reason: "mission has no code feature registry (truth_supported=false)" };
  }
  return read(signal, mission?.id ?? null);
}
