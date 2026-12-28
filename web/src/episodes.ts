import { getAuthEpoch, reportUnauthorizedStatus } from "./api.ts";
import { strictReader, type StrictReader } from "./wire.ts";

export const EPISODE_OUTCOMES = [
  "landed",
  "accepted",
  "rejected",
  "aborted",
  "over_budget",
  "cancelled",
  "in_flight",
] as const;
export type EpisodeOutcome = (typeof EPISODE_OUTCOMES)[number];
const DIFFICULTIES = ["l1", "l2", "l3"] as const;

const strictFail = (path: string, expected: string) => new Error(`${path} must be ${expected}`);
const sr = (v: unknown, path: string): StrictReader => strictReader(v, path, strictFail);

const parseReviewSync = (e: unknown, p: string) =>
  sr(e, p).fields({ event_seq: "n", at_ms: "n", revision: "n", accepted: "b", note: "s?" });
export type ReviewSyncPoint = ReturnType<typeof parseReviewSync>;

const parseGateSync = (e: unknown, p: string) =>
  sr(e, p).fields({
    event_seq: "n",
    at_ms: "n",
    revision: "n",
    verdict: "s",
    class: "s?",
    base: "s?",
    candidate: "s?",
    note: "s?",
  });
export type GateSyncPoint = ReturnType<typeof parseGateSync>;

const parseStage = (e: unknown, p: string) =>
  sr(e, p).fields({ event_seq: "n", at_ms: "n", kind: "s" });

function parseTaskEpisode(value: unknown, path: string) {
  const r = sr(value, path);
  return {
    ...r.fields({
      task_id: "n",
      mission_id: "n",
      kind: "s",
      agent_id: "s",
      session_id: "s",
      brief: "s",
      created_by: "s?",
      objective: "n?",
      scenario: "s?",
      model: "s",
      preset_id: "s?",
      first_preset_id: "s?",
      engine: "s?",
      model_label: "s?",
      reissue_of: "n?",
      continues: "n?",
      reassign_of: "n?",
      state: "s",
      rework: "n",
      quality_rejections: "n",
      reroutes: "n",
      restarts: "n",
      steals: "n",
      deliveries: "n",
      reports: "n",
      last_command_id: "n?",
      last_report: "s?",
      last_report_commit: "s?",
      review_note: "s?",
      base: "s?",
      candidate: "s?",
      metric: "s?",
      last_gate_verdict: "s?",
      terminal_by: "s?",
      terminal_reason: "s?",
      assigned_seq: "n",
      assigned_at_ms: "n",
      delivered_at_ms: "n?",
      closed_seq: "n?",
      closed_at_ms: "n?",
      updated_at_ms: "n",
    }),
    difficulty: r.oneOf("difficulty", DIFFICULTIES),
    pinned: r.o.pinned === undefined ? false : r.bool("pinned"),
    outcome: r.oneOf("outcome", EPISODE_OUTCOMES),
    review_sync_points: r.arr("review_sync_points", parseReviewSync),
    gate_verdicts: r.arr("gate_verdicts", parseGateSync),
    stages: r.arr("stages", parseStage),
  };
}
export type TaskEpisode = ReturnType<typeof parseTaskEpisode>;

function parseSummary(r: StrictReader) {
  return {
    ...r.fields({
      total: "n",
      landed: "n",
      accepted: "n",
      rejected: "n",
      cancelled: "n",
      aborted: "n",
      over_budget: "n",
      in_flight: "n",
      total_rework: "n",
      total_reroutes: "n",
      review_sync_points: "n",
      gate_verdicts: "n",
    }),
    warnings: r.o.warnings === undefined ? 0 : r.num("warnings"),
  };
}

export function parseEpisodesResponse(value: unknown) {
  const raw = sr(value, "episodes response");
  const summary = parseSummary(raw.obj("summary"));
  return {
    mission: raw.optNum("mission"),
    episodes: raw.arr("episodes", parseTaskEpisode),
    summary,
    parity_ok: raw.bool("parity_ok"),
    warnings: raw.o.warnings === undefined ? summary.warnings : raw.num("warnings"),
    drift_count: raw.o.drift_count === undefined ? 0 : raw.num("drift_count"),
  };
}
export type EpisodesResponse = ReturnType<typeof parseEpisodesResponse>;

export interface EpisodeFilter {
  missionId?: number | null;
  outcome?: EpisodeOutcome | "all" | null;
  reworkOnly?: boolean;
}
export type SyncPointItem =
  | { kind: "review"; sync: ReviewSyncPoint }
  | { kind: "gate"; sync: GateSyncPoint };
export type OptionalEpisodesResult =
  | { ok: true; notModified?: false; data: EpisodesResponse; etag: string | null }
  | { ok: true; notModified: true; etag: string | null }
  | { ok: false; error: string; status: number | null };

export interface FetchOptionalEpisodesOptions {
  missionId?: number | null;
  signal?: AbortSignal;
  headers?: Record<string, string>;
  etag?: string | null;
  fetchImpl?: typeof fetch;
}

export const episodesUrl = (missionId?: number | null): string =>
  typeof missionId === "number" && Number.isInteger(missionId)
    ? `/api/episodes?mission=${encodeURIComponent(String(missionId))}`
    : "/api/episodes";

export async function fetchOptionalEpisodes(
  options: FetchOptionalEpisodesOptions = {},
): Promise<OptionalEpisodesResult> {
  const fetchFn = options.fetchImpl ?? globalThis.fetch;
  if (typeof fetchFn !== "function") {
    return { ok: false, error: "fetch API unavailable", status: null };
  }
  const headers: Record<string, string> = {
    Accept: "application/json",
    ...(options.headers ?? {}),
    ...(options.etag ? { "If-None-Match": options.etag } : {}),
  };
  const authEpoch = getAuthEpoch();
  let res: Response;
  try {
    res = await fetchFn(episodesUrl(options.missionId), {
      method: "GET",
      signal: options.signal,
      cache: "no-cache",
      headers,
    });
  } catch (err) {
    return { ok: false, error: err instanceof Error ? err.message : String(err), status: null };
  }
  const etag = res.headers.get("ETag") ?? options.etag ?? null;
  if (res.status === 304) return { ok: true, notModified: true, etag };
  if (res.status === 401) {
    if (!options.signal?.aborted && getAuthEpoch() === authEpoch) reportUnauthorizedStatus(401);
    // 401 still falls through to the normal error result below.
  }
  if (!res.ok) {
    let message = `HTTP ${res.status}`;
    try {
      const text = await res.text();
      if (text) {
        try {
          const parsed = JSON.parse(text) as { error?: unknown };
          message =
            typeof parsed.error === "string" && parsed.error.length > 0 ? parsed.error : text;
        } catch {
          message = text;
        }
      }
    } catch {
      /* ignore */
    }
    return { ok: false, error: message, status: res.status };
  }
  try {
    return { ok: true, data: parseEpisodesResponse(await res.json()), etag };
  } catch (err) {
    return {
      ok: false,
      error: `invalid episodes payload: ${err instanceof Error ? err.message : String(err)}`,
      status: res.status,
    };
  }
}

export function filterEpisodes(
  episodes: readonly TaskEpisode[],
  filter: EpisodeFilter,
): TaskEpisode[] {
  return episodes.filter(
    (ep) =>
      !(
        typeof filter.missionId === "number" &&
        Number.isFinite(filter.missionId) &&
        ep.mission_id !== filter.missionId
      ) &&
      !(filter.outcome && filter.outcome !== "all" && ep.outcome !== filter.outcome) &&
      (!filter.reworkOnly || ep.rework > 0),
  );
}

export const episodeSyncPoints = (episode: TaskEpisode): SyncPointItem[] =>
  [
    ...episode.review_sync_points.map((sync): SyncPointItem => ({ kind: "review", sync })),
    ...episode.gate_verdicts.map((sync): SyncPointItem => ({ kind: "gate", sync })),
  ].sort(
    (a, b) =>
      a.sync.event_seq - b.sync.event_seq ||
      a.sync.at_ms - b.sync.at_ms ||
      (a.kind === b.kind ? 0 : a.kind === "review" ? -1 : 1),
  );

export const availableMissionIds = (episodes: readonly TaskEpisode[]): number[] =>
  [...new Set(episodes.map((e) => e.mission_id))].sort((a, b) => a - b);

const OUTCOME_TONE: Record<EpisodeOutcome, "success" | "info" | "warning" | "danger" | "neutral"> =
  {
    landed: "success",
    accepted: "success",
    in_flight: "info",
    over_budget: "warning",
    rejected: "danger",
    aborted: "danger",
    cancelled: "neutral",
  };
export const outcomeTone = (outcome: EpisodeOutcome) => OUTCOME_TONE[outcome];

export interface PresetEpisodeStats {
  total: number;
  landed: number;
  closed: number;
  inFlight: number;
  rework: number;
}

export function episodeStatsByPreset(
  episodes: readonly TaskEpisode[],
): Map<string, PresetEpisodeStats> {
  const stats = new Map<string, PresetEpisodeStats>();
  for (const ep of episodes) {
    if (ep.preset_id === null) continue;
    const e = stats.get(ep.preset_id) ?? { total: 0, landed: 0, closed: 0, inFlight: 0, rework: 0 };
    e.total += 1;
    e.rework += ep.rework;
    if (ep.outcome === "in_flight") e.inFlight += 1;
    else e.closed += 1;
    if (ep.outcome === "landed" || ep.outcome === "accepted") e.landed += 1;
    stats.set(ep.preset_id, e);
  }
  return stats;
}
