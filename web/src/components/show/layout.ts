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

export const SOURCES: Point = { x: 1400, y: 560 };
export const GITHUB_RADIUS = 92;

export const PLACE_SPECS: Record<Exclude<Place, "supervisor">, PlaceSpec> = {
  gateway: { x: 210, y: 480, label: "gateway", labelZh: "网关", shape: "control" },
  dispatcher: { x: 210, y: 650, label: "dispatcher", labelZh: "调度器", shape: "control" },
  bridge: { x: 690, y: 770, label: "Bridge", labelZh: "桥接器", shape: "control" },
  integrator: { x: 1060, y: 740, label: "integrator", labelZh: "集成器", shape: "control" },
  gate: { x: 1230, y: 740, label: "gate", labelZh: "门禁", shape: "control" },
  log: { x: 1110, y: 330, label: "event log", labelZh: "事件日志", shape: "storage" },
  transcripts: { x: 1330, y: 250, label: "transcripts", labelZh: "会话记录", shape: "storage" },
  workspace: { x: 1060, y: 560, label: "workspaces", labelZh: "工作区", shape: "storage" },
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
  { x: 210, label: "control", labelZh: "控制面", zone: { x: 90, y: 185, width: 240, height: 635 } },
  { x: 690, label: "compute", labelZh: "算力层", zone: { x: 400, y: 185, width: 580, height: 635 } },
  { x: 1260, label: "storage", labelZh: "存储层", zone: { x: 1005, y: 185, width: 515, height: 635 } },
] as const;
export const COLUMN_Y = 215;

export function localizeShowAgentLabel(agent: Pick<StageAgent, "role" | "label">, locale: Locale): string {
  if (agent.role === "supervisor") return tr(locale, "主控", "Supervisor");
  if (agent.role === "worker") {
    return /^\d+$/.test(agent.label)
      ? tr(locale, `代理 #${agent.label}`, `Worker #${agent.label}`)
      : tr(locale, `代理 ${agent.label}`, `Worker ${agent.label}`);
  }
  return agent.label;
}

const SUPERVISOR: Point = { x: 210, y: 310 };
const RESIDENT_ROW = { x: 590, y: 310, step: 200 };
const WORKERS = { x: 470, y: 470, columns: 6, step: 88, rowStep: 84 };

export function workerPoint(slot: number): Point {
  const column = slot % WORKERS.columns;
  const row = Math.floor(slot / WORKERS.columns) % 3;
  const shift = row % 2 === 1 ? WORKERS.step / 2 : 0;
  return { x: WORKERS.x + column * WORKERS.step + shift, y: WORKERS.y + row * WORKERS.rowStep };
}

const residentRank = (id: string) => (id.endsWith("_rsi") ? 0 : id.endsWith("_supply") ? 1 : 2);

export function residentOrder(stage: Stage): string[] {
  return Object.values(stage.agents)
    .filter((a) => a.role === "resident")
    .map((a) => a.agentId)
    .sort((a, b) => residentRank(a) - residentRank(b) || a.localeCompare(b));
}

export function pointOf(key: NodeKey, stage: Stage): Point | null {
  if (key === "supervisor") return SUPERVISOR;
  if (!key.startsWith("agent:")) {
    const place = PLACE_SPECS[key as Exclude<Place, "supervisor">];
    return place ? { x: place.x, y: place.y } : null;
  }
  const agentId = key.slice("agent:".length);
  const agent = stage.agents[agentId];
  if (!agent) return null;
  if (agent.role === "supervisor") return SUPERVISOR;
  if (agent.role === "resident") {
    return { x: RESIDENT_ROW.x + residentOrder(stage).indexOf(agentId) * RESIDENT_ROW.step, y: RESIDENT_ROW.y };
  }
  return workerPoint(agent.slot);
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
    const bow = vertical ? Math.min(54, Math.max(42, len * 0.24)) : Math.min(56, len * 0.12);
    const sign = vertical ? (dy >= 0 ? 1 : -1) : (dx >= 0 ? -1 : 1);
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
