import type { RsiMission, RsiObjective } from "./rsi.ts";

export interface ProgressPoint {
  objective: number;
  task: number | null;
  at_ms: number;
  settled: number;
  on_base: boolean;
}

export interface SettledProgress {
  total: number;
  settled: number;
  points: ProgressPoint[];
}

type ProgressMission = Pick<RsiMission, "objectives">;
type ProgressObjective = Pick<RsiObjective, "id" | "status" | "metric" | "landings" | "solved_on_base">;

const finite = (v: unknown): v is number => typeof v === "number" && Number.isFinite(v);

function settledAt(objective: ProgressObjective): Omit<ProgressPoint, "settled"> | null {
  let first: { task: number; at_ms: number } | null = null;
  for (const l of Array.isArray(objective.landings) ? objective.landings : []) {
    if (!l || !finite(l.at_ms)) continue;
    if (!first || l.at_ms < first.at_ms || (l.at_ms === first.at_ms && l.task < first.task)) {
      first = { task: l.task, at_ms: l.at_ms };
    }
  }
  if (first) return { objective: objective.id, task: first.task, at_ms: first.at_ms, on_base: false };
  const record = objective.solved_on_base;
  if (record && finite(record.at_ms)) {
    return {
      objective: objective.id,
      task: finite(record.task) ? record.task : null,
      at_ms: record.at_ms,
      on_base: true,
    };
  }
  return null;
}

export function settledProgress(mission: ProgressMission): SettledProgress {
  const objectives: ProgressObjective[] = Array.isArray(mission.objectives) ? mission.objectives : [];
  const settled = objectives.filter((o) => o.status === "solved" || o.status === "met");
  const placed = settled
    .map(settledAt)
    .filter((p): p is Omit<ProgressPoint, "settled"> => p !== null)
    .sort((a, b) => a.at_ms - b.at_ms || a.objective - b.objective);
  return {
    total: objectives.length,
    settled: settled.length,
    points: placed.map((point, i) => ({ ...point, settled: i + 1 })),
  };
}

export function progressTitle(progress: Pick<SettledProgress, "settled" | "total">): string {
  return `${progress.settled} of ${progress.total} objectives settled`;
}

export function chartsProgress(mission: ProgressMission): boolean {
  return !(Array.isArray(mission.objectives) ? mission.objectives : []).some((o) => Boolean(o.metric));
}
