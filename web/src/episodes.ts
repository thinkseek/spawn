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
export type EpisodeDifficulty = "l1" | "l2" | "l3";

export interface ReviewSyncPoint {
  event_seq: number;
  at_ms: number;
  revision: number;
  accepted: boolean;
  note: string | null;
}
export interface GateSyncPoint {
  event_seq: number;
  at_ms: number;
  revision: number;
  verdict: string;
  class: string | null;
  base: string | null;
  candidate: string | null;
  note: string | null;
}
export interface EpisodeStage {
  event_seq: number;
  at_ms: number;
  kind: string;
}

export interface TaskEpisode {
  task_id: number;
  mission_id: number;
  kind: string;
  agent_id: string;
  session_id: string;
  brief: string;
  created_by: string | null;
  objective: number | null;
  scenario: string | null;
  model: string;
  difficulty: EpisodeDifficulty;
  preset_id: string | null;
  first_preset_id: string | null;
  engine: string | null;
  model_label: string | null;
  pinned: boolean;
  reissue_of: number | null;
  continues: number | null;
  reassign_of: number | null;
  state: string;
  outcome: EpisodeOutcome;
  rework: number;
  quality_rejections: number;
  reroutes: number;
  restarts: number;
  steals: number;
  deliveries: number;
  reports: number;
  last_command_id: number | null;
  last_report: string | null;
  last_report_commit: string | null;
  review_note: string | null;
  base: string | null;
  candidate: string | null;
  metric: string | null;
  last_gate_verdict: string | null;
  review_sync_points: ReviewSyncPoint[];
  gate_verdicts: GateSyncPoint[];
  terminal_by: string | null;
  terminal_reason: string | null;
  assigned_seq: number;
  assigned_at_ms: number;
  delivered_at_ms: number | null;
  closed_seq: number | null;
  closed_at_ms: number | null;
  updated_at_ms: number;
  stages: EpisodeStage[];
}

export interface EpisodeSummary {
  total: number;
  landed: number;
  accepted: number;
  rejected: number;
  cancelled: number;
  aborted: number;
  over_budget: number;
  in_flight: number;
  total_rework: number;
  total_reroutes: number;
  review_sync_points: number;
  gate_verdicts: number;
  warnings: number;
}

export interface EpisodesResponse {
  mission: number | null;
  episodes: TaskEpisode[];
  summary: EpisodeSummary;
  parity_ok: boolean;
  warnings: number;
  drift_count: number;
}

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

type JsonObject = Record<string, unknown>;
const OUTCOME_SET = new Set<string>(EPISODE_OUTCOMES);
const DIFFICULTY_SET = new Set<string>(["l1", "l2", "l3"]);

const fail = (msg: string): never => {
  throw new Error(msg);
};
const asObj = (v: unknown, c: string): JsonObject =>
  v !== null && typeof v === "object" && !Array.isArray(v)
    ? (v as JsonObject)
    : fail(`${c} must be an object`);
const asArr = (v: unknown, c: string): unknown[] =>
  Array.isArray(v) ? v : fail(`${c} must be an array`);
const asStr = (v: unknown, c: string): string =>
  typeof v === "string" ? v : fail(`${c} must be a string`);
const optStr = (v: unknown, c: string): string | null =>
  v == null ? null : typeof v === "string" ? v : fail(`${c} must be a string or null`);
const asNum = (v: unknown, c: string): number =>
  typeof v === "number" && Number.isFinite(v) ? v : fail(`${c} must be a finite number`);
const optNum = (v: unknown, c: string): number | null =>
  v == null
    ? null
    : typeof v === "number" && Number.isFinite(v)
      ? v
      : fail(`${c} must be a finite number or null`);
const asBool = (v: unknown, c: string): boolean =>
  typeof v === "boolean" ? v : fail(`${c} must be a boolean`);

function asEnum<T extends string>(v: unknown, set: Set<string>, name: string, c: string): T {
  const s = asStr(v, c);
  if (!set.has(s)) fail(`${c} has invalid ${name}: ${JSON.stringify(s)}`);
  return s as T;
}

function parseTaskEpisode(value: unknown, index: number): TaskEpisode {
  const c = `episodes[${index}]`;
  const r = asObj(value, c);
  return {
    task_id: asNum(r.task_id, `${c}.task_id`),
    mission_id: asNum(r.mission_id, `${c}.mission_id`),
    kind: asStr(r.kind, `${c}.kind`),
    agent_id: asStr(r.agent_id, `${c}.agent_id`),
    session_id: asStr(r.session_id, `${c}.session_id`),
    brief: asStr(r.brief, `${c}.brief`),
    created_by: optStr(r.created_by, `${c}.created_by`),
    objective: optNum(r.objective, `${c}.objective`),
    scenario: optStr(r.scenario, `${c}.scenario`),
    model: asStr(r.model, `${c}.model`),
    difficulty: asEnum<EpisodeDifficulty>(
      r.difficulty,
      DIFFICULTY_SET,
      "EpisodeDifficulty",
      `${c}.difficulty`,
    ),
    preset_id: optStr(r.preset_id, `${c}.preset_id`),
    first_preset_id: optStr(r.first_preset_id, `${c}.first_preset_id`),
    engine: optStr(r.engine, `${c}.engine`),
    model_label: optStr(r.model_label, `${c}.model_label`),
    pinned: r.pinned === undefined ? false : asBool(r.pinned, `${c}.pinned`),
    reissue_of: optNum(r.reissue_of, `${c}.reissue_of`),
    continues: optNum(r.continues, `${c}.continues`),
    reassign_of: optNum(r.reassign_of, `${c}.reassign_of`),
    state: asStr(r.state, `${c}.state`),
    outcome: asEnum<EpisodeOutcome>(r.outcome, OUTCOME_SET, "EpisodeOutcome", `${c}.outcome`),
    rework: asNum(r.rework, `${c}.rework`),
    quality_rejections: asNum(r.quality_rejections, `${c}.quality_rejections`),
    reroutes: asNum(r.reroutes, `${c}.reroutes`),
    restarts: asNum(r.restarts, `${c}.restarts`),
    steals: asNum(r.steals, `${c}.steals`),
    deliveries: asNum(r.deliveries, `${c}.deliveries`),
    reports: asNum(r.reports, `${c}.reports`),
    last_command_id: optNum(r.last_command_id, `${c}.last_command_id`),
    last_report: optStr(r.last_report, `${c}.last_report`),
    last_report_commit: optStr(r.last_report_commit, `${c}.last_report_commit`),
    review_note: optStr(r.review_note, `${c}.review_note`),
    base: optStr(r.base, `${c}.base`),
    candidate: optStr(r.candidate, `${c}.candidate`),
    metric: optStr(r.metric, `${c}.metric`),
    last_gate_verdict: optStr(r.last_gate_verdict, `${c}.last_gate_verdict`),
    review_sync_points: asArr(r.review_sync_points, `${c}.review_sync_points`).map((e, i) => {
      const p = `${c}.review_sync_points[${i}]`,
        o = asObj(e, p);
      return {
        event_seq: asNum(o.event_seq, `${p}.event_seq`),
        at_ms: asNum(o.at_ms, `${p}.at_ms`),
        revision: asNum(o.revision, `${p}.revision`),
        accepted: asBool(o.accepted, `${p}.accepted`),
        note: optStr(o.note, `${p}.note`),
      };
    }),
    gate_verdicts: asArr(r.gate_verdicts, `${c}.gate_verdicts`).map((e, i) => {
      const p = `${c}.gate_verdicts[${i}]`,
        o = asObj(e, p);
      return {
        event_seq: asNum(o.event_seq, `${p}.event_seq`),
        at_ms: asNum(o.at_ms, `${p}.at_ms`),
        revision: asNum(o.revision, `${p}.revision`),
        verdict: asStr(o.verdict, `${p}.verdict`),
        class: optStr(o.class, `${p}.class`),
        base: optStr(o.base, `${p}.base`),
        candidate: optStr(o.candidate, `${p}.candidate`),
        note: optStr(o.note, `${p}.note`),
      };
    }),
    terminal_by: optStr(r.terminal_by, `${c}.terminal_by`),
    terminal_reason: optStr(r.terminal_reason, `${c}.terminal_reason`),
    assigned_seq: asNum(r.assigned_seq, `${c}.assigned_seq`),
    assigned_at_ms: asNum(r.assigned_at_ms, `${c}.assigned_at_ms`),
    delivered_at_ms: optNum(r.delivered_at_ms, `${c}.delivered_at_ms`),
    closed_seq: optNum(r.closed_seq, `${c}.closed_seq`),
    closed_at_ms: optNum(r.closed_at_ms, `${c}.closed_at_ms`),
    updated_at_ms: asNum(r.updated_at_ms, `${c}.updated_at_ms`),
    stages: asArr(r.stages, `${c}.stages`).map((e, i) => {
      const p = `${c}.stages[${i}]`,
        o = asObj(e, p);
      return {
        event_seq: asNum(o.event_seq, `${p}.event_seq`),
        at_ms: asNum(o.at_ms, `${p}.at_ms`),
        kind: asStr(o.kind, `${p}.kind`),
      };
    }),
  };
}

export function episodesUrl(missionId?: number | null): string {
  return typeof missionId === "number" && Number.isInteger(missionId)
    ? `/api/episodes?mission=${encodeURIComponent(String(missionId))}`
    : "/api/episodes";
}

export function parseEpisodesResponse(value: unknown): EpisodesResponse {
  const raw = asObj(value, "episodes response");
  const s = asObj(raw.summary, "summary");
  const summary: EpisodeSummary = {
    total: asNum(s.total, "summary.total"),
    landed: asNum(s.landed, "summary.landed"),
    accepted: asNum(s.accepted, "summary.accepted"),
    rejected: asNum(s.rejected, "summary.rejected"),
    cancelled: asNum(s.cancelled, "summary.cancelled"),
    aborted: asNum(s.aborted, "summary.aborted"),
    over_budget: asNum(s.over_budget, "summary.over_budget"),
    in_flight: asNum(s.in_flight, "summary.in_flight"),
    total_rework: asNum(s.total_rework, "summary.total_rework"),
    total_reroutes: asNum(s.total_reroutes, "summary.total_reroutes"),
    review_sync_points: asNum(s.review_sync_points, "summary.review_sync_points"),
    gate_verdicts: asNum(s.gate_verdicts, "summary.gate_verdicts"),
    warnings: s.warnings === undefined ? 0 : asNum(s.warnings, "summary.warnings"),
  };
  return {
    mission: optNum(raw.mission, "mission"),
    episodes: asArr(raw.episodes, "episodes").map(parseTaskEpisode),
    summary,
    parity_ok: asBool(raw.parity_ok, "parity_ok"),
    warnings: raw.warnings === undefined ? summary.warnings : asNum(raw.warnings, "warnings"),
    drift_count: raw.drift_count === undefined ? 0 : asNum(raw.drift_count, "drift_count"),
  };
}

export async function fetchOptionalEpisodes(
  options: FetchOptionalEpisodesOptions = {},
): Promise<OptionalEpisodesResult> {
  const fetchFn = options.fetchImpl ?? globalThis.fetch;
  if (typeof fetchFn !== "function")
    return { ok: false, error: "fetch API unavailable", status: null };
  const headers: Record<string, string> = {
    Accept: "application/json",
    ...(options.headers ?? {}),
  };
  if (options.etag) headers["If-None-Match"] = options.etag;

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
  return episodes.filter((ep) => {
    if (
      typeof filter.missionId === "number" &&
      Number.isFinite(filter.missionId) &&
      ep.mission_id !== filter.missionId
    )
      return false;
    if (filter.outcome && filter.outcome !== "all" && ep.outcome !== filter.outcome) return false;
    return !filter.reworkOnly || ep.rework > 0;
  });
}

export function episodeSyncPoints(episode: TaskEpisode): SyncPointItem[] {
  return [
    ...episode.review_sync_points.map((sync): SyncPointItem => ({ kind: "review", sync })),
    ...episode.gate_verdicts.map((sync): SyncPointItem => ({ kind: "gate", sync })),
  ].sort(
    (a, b) =>
      a.sync.event_seq - b.sync.event_seq ||
      a.sync.at_ms - b.sync.at_ms ||
      (a.kind === b.kind ? 0 : a.kind === "review" ? -1 : 1),
  );
}

export function availableMissionIds(episodes: readonly TaskEpisode[]): number[] {
  return [...new Set(episodes.map((e) => e.mission_id))].sort((a, b) => a - b);
}

export function outcomeTone(
  outcome: EpisodeOutcome,
): "success" | "info" | "warning" | "danger" | "neutral" {
  switch (outcome) {
    case "landed":
    case "accepted":
      return "success";
    case "in_flight":
      return "info";
    case "over_budget":
      return "warning";
    case "rejected":
    case "aborted":
      return "danger";
    case "cancelled":
      return "neutral";
  }
}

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
