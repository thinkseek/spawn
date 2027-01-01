import { scaleLinear } from "d3-scale";
import { curveNatural, line } from "d3-shape";

import { tr, type Locale } from "../../i18n";
import type { NodeKey, Place, Stage, StageAgent, Tone } from "../../show";

export const WIDTH = 1600;
export const HEIGHT = 900;

export interface Point {
  x: number;
  y: number;
}

export type Shape = "control" | "storage" | "compute";

export interface PlaceSpec extends Point {
  label: string;
  labelZh: string;
  shape: Shape;
}

export const SOURCES: Point = { x: 1390, y: 550 };
export const GITHUB_RADIUS = 86;

export const PLACE_SPECS: Record<Exclude<Place, "supervisor">, PlaceSpec> = {
  gateway: { x: 208, y: 480, label: "gateway", labelZh: "网关", shape: "control" },
  dispatcher: { x: 208, y: 660, label: "dispatcher", labelZh: "调度器", shape: "control" },
  bridge: { x: 680, y: 760, label: "Bridge", labelZh: "桥接器", shape: "control" },
  integrator: { x: 1120, y: 745, label: "integrator", labelZh: "集成器", shape: "control" },
  gate: { x: 1300, y: 745, label: "gate", labelZh: "门禁", shape: "control" },
  log: { x: 1135, y: 345, label: "event log", labelZh: "事件日志", shape: "storage" },
  transcripts: { x: 1385, y: 290, label: "transcripts", labelZh: "会话记录", shape: "storage" },
  workspace: { x: 1120, y: 550, label: "workspaces", labelZh: "工作区", shape: "storage" },
  sources: { ...SOURCES, label: "mission sources", labelZh: "项目代码库", shape: "storage" },
  github: {
    x: SOURCES.x + GITHUB_RADIUS * Math.cos(-Math.PI / 5),
    y: SOURCES.y + GITHUB_RADIUS * Math.sin(-Math.PI / 5),
    label: "GitHub",
    labelZh: "GitHub",
    shape: "storage",
  },
};

export const COLUMNS = [
  { x: 208, label: "control", labelZh: "控制面", zone: { x: 80, y: 180, width: 256, height: 645 } },
  { x: 680, label: "compute", labelZh: "算力层", zone: { x: 386, y: 180, width: 588, height: 645 } },
  { x: 1272, label: "storage", labelZh: "存储层", zone: { x: 1024, y: 180, width: 496, height: 645 } },
] as const;
export const COLUMN_Y = 208;
export const COLUMN_DIVIDER_Y = 224;
export const COLUMN_FLOW_X = [361, 999] as const;

export function localizeShowAgentLabel(agent: Pick<StageAgent, "role" | "label">, locale: Locale): string {
  if (agent.role === "supervisor") return tr(locale, "主控", "Supervisor");
  if (agent.role === "worker") {
    return /^\d+$/.test(agent.label)
      ? tr(locale, `代理 #${agent.label}`, `Worker #${agent.label}`)
      : tr(locale, `代理 ${agent.label}`, `Worker ${agent.label}`);
  }
  return agent.label;
}

const SUPERVISOR: Point = { x: 208, y: 300 };
const WORKERS = { x: 454, y: 452, columns: 6, step: 82, rowStep: 88 };
export const SHOW_COMPACT_WORKER_THRESHOLD = 18;
export const SHOW_MAX_VISIBLE_WORKERS = 47;

export function residentPoint(index: number, total: number): Point {
  if (total <= 1) return { x: 680, y: 305 };
  if (total === 2) return { x: 570 + index * 220, y: 305 };
  const perRow = Math.min(5, Math.max(2, Math.ceil(total / Math.ceil(total / 5))));
  const row = Math.floor(index / perRow), col = index % perRow, rowCount = Math.min(perRow, total - row * perRow);
  const x = rowCount === 1 ? 680 : 454 + (col * 452) / (rowCount - 1);
  return { x, y: 292 + row * 56 };
}

export function workerPoint(slot: number, totalWorkers = SHOW_COMPACT_WORKER_THRESHOLD): Point {
  if (totalWorkers <= SHOW_COMPACT_WORKER_THRESHOLD) {
    const column = slot % WORKERS.columns, row = Math.floor(slot / WORKERS.columns) % 3;
    return { x: WORKERS.x + column * WORKERS.step + (row % 2 === 1 ? WORKERS.step / 2 : 0), y: WORKERS.y + row * WORKERS.rowStep };
  }
  const clamped = Math.min(Math.max(0, slot), SHOW_MAX_VISIBLE_WORKERS), row = Math.floor(clamped / 8);
  return { x: 436 + (clamped % 8) * 64 + (row % 2 === 1 ? 21 : 0), y: 418 + row * 52 };
}

const residentRank = (id: string) => (id.endsWith("_rsi") ? 0 : id.endsWith("_supply") ? 1 : 2);
export const residentOrder = (stage: Stage): string[] =>
  Object.values(stage.agents).filter((a) => a.role === "resident").map((a) => a.agentId).sort((a, b) => residentRank(a) - residentRank(b) || a.localeCompare(b));
export const orderedWorkers = (stage: Stage): StageAgent[] =>
  Object.values(stage.agents).filter((a) => a.role === "worker").sort((a, b) => Number(b.running) - Number(a.running) || a.slot - b.slot || a.agentId.localeCompare(b.agentId));

export function pointOf(key: NodeKey, stage: Stage): Point | null {
  if (key === "supervisor") return SUPERVISOR;
  if (!key.startsWith("agent:")) { const place = PLACE_SPECS[key as Exclude<Place, "supervisor">]; return place ? { x: place.x, y: place.y } : null; }
  const agentId = key.slice("agent:".length), agent = stage.agents[agentId];
  if (!agent) return null;
  if (agent.role === "supervisor") return SUPERVISOR;
  if (agent.role === "resident") { const order = residentOrder(stage); return residentPoint(Math.max(0, order.indexOf(agentId)), order.length); }
  const workers = orderedWorkers(stage);
  if (workers.length <= SHOW_COMPACT_WORKER_THRESHOLD) return workerPoint(agent.slot, workers.length);
  const idx = workers.findIndex((w) => w.agentId === agentId);
  return workerPoint(idx < 0 ? SHOW_MAX_VISIBLE_WORKERS : Math.min(idx, SHOW_MAX_VISIBLE_WORKERS), workers.length);
}

const curve = line<Point>()
  .x((p) => p.x)
  .y((p) => p.y)
  .curve(curveNatural);

function bowed(points: Point[]): Point[] {
  const out: Point[] = [points[0]];
  for (let i = 1; i < points.length; i += 1) {
    const a = points[i - 1];
    const b = points[i];
    const dx = b.x - a.x;
    const dy = b.y - a.y;
    const len = Math.hypot(dx, dy) || 1;
    const vertical = Math.abs(dx) < Math.abs(dy) * 0.5;
    if (vertical) {
      const bow = Math.min(62, Math.max(54, len * 0.32));
      const sign = dy >= 0 ? 1 : -1;
      const sx = -(dy / len) * bow * sign;
      const sy = (dx / len) * bow * sign;
      out.push(
        { x: a.x + dx * 0.22 + sx * 0.85, y: a.y + dy * 0.22 + sy * 0.85 },
        { x: a.x + dx * 0.78 + sx * 0.85, y: a.y + dy * 0.78 + sy * 0.85 },
        b,
      );
      continue;
    }
    const bow = Math.min(54, len * 0.13);
    const sign = dx >= 0 ? -1 : 1;
    out.push(
      { x: (a.x + b.x) / 2 - (dy / len) * bow * sign, y: (a.y + b.y) / 2 + (dx / len) * bow * sign },
      b,
    );
  }
  return out;
}

export function routePath(route: NodeKey[], stage: Stage): string | null {
  const points = route.map((key) => pointOf(key, stage));
  return points.some((p) => p === null) ? null : curve(bowed(points as Point[]));
}

export const travelSeconds = scaleLinear().domain([0, 1400]).range([1.1, 3.2]).clamp(true);

export const TONE_COLOR: Record<Tone, string> = {
  commit: "var(--trace-execution)",
  command: "var(--trace-turn)",
  task: "var(--trace-tool)",
  landing: "var(--wait-mark)",
  trace: "var(--trace-command)",
};

export const TONE_LABEL: Record<Tone, [string, string]> = {
  trace: ["事件写入", "event appended"],
  commit: ["代码提交", "commit"],
  command: ["控制指令", "command"],
  task: ["任务 / 门禁", "task / gate"],
  landing: ["交付落地", "landing"],
};

export const VERDICT_COLOR = { accepted: "var(--ok-mark)", rejected: "var(--fail-mark)" } as const;
