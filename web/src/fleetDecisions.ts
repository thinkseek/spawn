import {
  readNumber as num,
  readObject as record,
  readOptionalNumber as maybeNum,
} from "./wire.ts";

export const LADDER_STEPS = ["rules", "model", "dispatcher", "supervisor", "human"] as const;
export type LadderStepId = (typeof LADDER_STEPS)[number] | "liveness";

export interface JudgementFigures {
  window: string;
  total: number;
  rules: number;
  jev: number;
  other: number;
  jevShare: number | null;
  unavailable: number;
  disagreed: number;
  jevP50Ms: number | null;
}

export interface LadderFigures {
  window: string;
  counts: Record<LadderStepId, number>;
  extra: Array<[string, number]>;
  total: number;
  humanPerAgentHour: number | null;
  agentHours: number | null;
  failuresPerHour: number | null;
}

export interface MissionIdle {
  mission: number;
  text: string;
  hours: number;
  idleHours: number;
  pausedHours: number;
  idle: boolean;
  ownerWork: boolean;
}

export interface DecisionWindow {
  judgements: JudgementFigures;
  ladder: LadderFigures;
  interventionsByKind?: Record<string, number>;
  idleHoursByMission?: MissionIdle[];
}

export interface HealthLike {
  last_hour: {
    judgements: number;
    by_judge: Record<string, number>;
    judge_unavailable: number;
    model_latency_p50_ms: number | null;
    disagreements: number;
    failures: number;
  };
  ladder_24h: Record<string, number>;
  ladder_extra: Array<[string, number]>;
  agent_hours_24h: number | null;
  human_per_agent_hour: number | null;
}

const WINDOW_WORDS: Record<string, string> = {
  "24h": "24 h",
  "7d": "7 d",
  "30d": "30 d",
  "90d": "90 d",
};
export const windowWords = (window: string): string => (Object.hasOwn(WINDOW_WORDS, window) ? WINDOW_WORDS[window] : window);

function buildDecisionWindow(params: {
  judgementWindow: string;
  ladderWindow: string;
  byJudge: Record<string, unknown>;
  judgementTotal: number;
  unavailable: number;
  disagreed: number;
  jevP50Ms: number | null;
  ladderRaw: Record<string, unknown>;
  extra: Array<[string, number]>;
  humanPerAgentHour: number | null;
  agentHours: number | null;
  failuresPerHour: number | null;
}): DecisionWindow {
  const jev = num(params.byJudge.jev);
  const rules = num(params.byJudge.rules);
  const counted = Object.values(params.byJudge).reduce<number>((sum, n) => sum + num(n), 0);
  const total = Math.max(params.judgementTotal, counted);
  const counts = {} as Record<LadderStepId, number>;
  for (const step of [...LADDER_STEPS, "liveness"] as const) counts[step] = num(params.ladderRaw[step]);
  return {
    judgements: {
      window: params.judgementWindow,
      total,
      rules,
      jev,
      other: Math.max(0, total - jev - rules),
      jevShare: total > 0 ? jev / total : null,
      unavailable: params.unavailable,
      disagreed: params.disagreed,
      jevP50Ms: params.jevP50Ms,
    },
    ladder: {
      window: params.ladderWindow,
      counts,
      extra: params.extra,
      total: Object.values(counts).reduce((sum, n) => sum + n, 0),
      humanPerAgentHour: params.humanPerAgentHour,
      agentHours: params.agentHours,
      failuresPerHour: params.failuresPerHour,
    },
  };
}

export function decisionsFromApi(answer: unknown): DecisionWindow {
  const raw = record(answer);
  const words = windowWords(typeof raw.window === "string" ? raw.window : "");
  const extra: Array<[string, number]> = Array.isArray(raw.ladder_extra)
    ? raw.ladder_extra
        .filter((e): e is [string, number] => Array.isArray(e) && typeof e[0] === "string")
        .map(([tier, n]) => [tier, num(n)])
    : [];
  const judged = record(raw.judgements);
  const byKind: Record<string, number> = {};
  for (const [kind, n] of Object.entries(record(record(raw.interventions).by_kind))) {
    Object.defineProperty(byKind, kind, { value: num(n), enumerable: true, configurable: true, writable: true });
  }
  const missions = Array.isArray(raw.missions) ? raw.missions : [];
  return {
    ...buildDecisionWindow({
      judgementWindow: words,
      ladderWindow: words,
      byJudge: record(judged.by_judge),
      judgementTotal: num(judged.total),
      unavailable: num(judged.judge_unavailable),
      disagreed: num(judged.disagreements),
      jevP50Ms: maybeNum(judged.model_latency_p50_ms),
      ladderRaw: record(raw.ladder),
      extra,
      humanPerAgentHour: maybeNum(raw.human_per_agent_hour),
      agentHours: maybeNum(raw.agent_hours),
      failuresPerHour: null,
    }),
    interventionsByKind: byKind,
    idleHoursByMission: missions.map((entry) => {
      const m = record(entry);
      return {
        mission: num(m.mission),
        text: typeof m.text === "string" ? m.text : "",
        hours: num(m.hours),
        idleHours: num(m.idle_hours),
        pausedHours: num(m.paused_hours),
        idle: m.idle === true && m.owner_work !== true,
        ownerWork: m.owner_work === true,
      };
    }),
  };
}

export const decisionsFromHealth = (health: HealthLike): DecisionWindow =>
  buildDecisionWindow({
    judgementWindow: "last hour",
    ladderWindow: "24 h",
    byJudge: health.last_hour.by_judge,
    judgementTotal: health.last_hour.judgements,
    unavailable: health.last_hour.judge_unavailable,
    disagreed: health.last_hour.disagreements,
    jevP50Ms: health.last_hour.model_latency_p50_ms,
    ladderRaw: health.ladder_24h,
    extra: health.ladder_extra,
    humanPerAgentHour: health.human_per_agent_hour,
    agentHours: health.agent_hours_24h,
    failuresPerHour: health.last_hour.failures,
  });
