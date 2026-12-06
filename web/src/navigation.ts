/** Side-tab navigation taxonomy for the Spawn web console.
 *
 * Primary views (Overview, Missions, Agents, Feature Map) lead, Cost and
 * Hardware follow, and the two engineering diagnostics (Scorecard, Grading)
 * fold away. Sessions has its own entry below them; Show is an unlisted
 * wall-screen route (`#/show?present`). */

import type { Locale } from "./i18n.ts";

export type NavView =
  | "fleet"
  | "missions"
  | "agents"
  | "features"
  | "cost"
  | "hardware"
  | "scorecard"
  | "grading"
  | "sessions"
  | "terminal"
  | "show";

export type NavGroupId = "primary" | "secondary" | "diagnostics";

export interface NavEntry {
  id: NavView;
  group: NavGroupId;
  description: Record<Locale, string>;
}

/** Primary views always visible in the top section of the side navigation. */
export const PRIMARY_VIEWS: readonly NavView[] = ["fleet", "missions", "agents", "features"];

/** Secondary operational views (Cost and Hardware sit below primary views). */
export const SECONDARY_VIEWS: readonly NavView[] = ["cost", "hardware"];

/** Engineering diagnostics tucked under the collapsible Diagnostics group. */
export const DIAGNOSTIC_VIEWS: readonly NavView[] = ["scorecard", "grading"];

const DIAGNOSTIC_SET = new Set<NavView>(DIAGNOSTIC_VIEWS);

/** Complete ordered navigation taxonomy (every listed view, nothing unlisted). */
export const NAV_ENTRIES: readonly NavEntry[] = [
  {
    id: "fleet",
    group: "primary",
    description: { zh: "系统运行状态与任务完成度总览", en: "System health and mission completion overview" },
  },
  {
    id: "missions",
    group: "primary",
    description: { zh: "任务时间轴、目标进展与门禁结果", en: "Mission timeline, objective progress and gate results" },
  },
  {
    id: "agents",
    group: "primary",
    description: { zh: "在线 Agent 状态与实时终端控制台", en: "Live agents and interactive terminal console" },
  },
  {
    id: "features",
    group: "primary",
    description: { zh: "能力拓扑、依赖关系与文件覆盖", en: "Capability spine, dependencies and file coverage" },
  },
  {
    id: "cost",
    group: "secondary",
    description: { zh: "模型费用与 Token 消耗分布", en: "Model spend and token usage breakdown" },
  },
  {
    id: "hardware",
    group: "secondary",
    description: { zh: "节点硬件规格与 CPU/内存/Token 统一趋势", en: "Node hardware specs & unified CPU/Memory/Token telemetry" },
  },
  {
    id: "scorecard",
    group: "diagnostics",
    description: { zh: "工程质量评分卡与自治指标", en: "Multi-day engineering scorecard and metrics" },
  },
  {
    id: "grading",
    group: "diagnostics",
    description: { zh: "任务难度评级与预设路由统计", en: "Task difficulty grading and preset routing" },
  },
];

/** A retired route's hash and the live view (and sub-path) that answers it
 * now; `#/rsi` lives on in Missions, `#/coverage` in the Feature Map's
 * Coverage tab, `#/alerts` on Home, `#/storage` in Hardware. */
export const RETIRED_ROUTES: ReadonlyArray<{ hash: string; view: NavView; detail: string | null }> = [
  { hash: "#/rsi", view: "missions", detail: null },
  { hash: "#/coverage", view: "features", detail: "coverage" },
  { hash: "#/alerts", view: "fleet", detail: null },
  { hash: "#/storage", view: "hardware", detail: null },
];

/** The live route a retired hash answers to, or null for any other hash. */
export function retiredRoute(hash: string): { view: NavView; detail: string | null } | null {
  const hit = RETIRED_ROUTES.find(
    (entry) => hash === entry.hash || hash.startsWith(`${entry.hash}/`) || hash.startsWith(`${entry.hash}?`),
  );
  return hit ? { view: hit.view, detail: hit.detail } : null;
}

/** Returns true when `view` belongs to the collapsible Diagnostics group. */
export function isDiagnosticView(view: NavView): boolean {
  return DIAGNOSTIC_SET.has(view);
}

/** Auto-expands Diagnostics when the user navigated directly to a diagnostic route, unless manually toggled on that route. */
export function shouldExpandDiagnostics(
  stored: "open" | "closed",
  activeView: NavView,
  manualOverride: "open" | "closed" | null = null,
): boolean {
  if (manualOverride !== null) return manualOverride === "open";
  return stored === "open" || isDiagnosticView(activeView);
}

/** Where the page is: a view and its sub-path (the agent open on Overview,
 * the terminal address on Agents, the session on Sessions, `coverage` on the
 * Feature Map). */
export interface Route {
  view: NavView;
  detail: string | null;
}

/** Views whose route carries no sub-path. */
const PLAIN_VIEWS = ["missions", "cost", "scorecard", "grading", "show"] as const;

/** The Feature Map's tabs a route may name (`#/features/<tab>`). */
export const FEATURE_TABS = ["coverage"] as const;

function decoded(part: string): string | null {
  try {
    return decodeURIComponent(part);
  } catch {
    return null;
  }
}

function queryParam(hash: string, key: string): string | null {
  const qIdx = hash.indexOf("?");
  if (qIdx < 0) return null;
  try {
    const raw = new URLSearchParams(hash.slice(qIdx + 1)).get(key);
    return raw && raw.trim() ? raw.trim() : null;
  } catch {
    return null;
  }
}

/** A positive integer query param, or null when absent/malformed. */
function positiveIdParam(hash: string, key: string): number | null {
  const raw = queryParam(hash, key);
  if (raw === null) return null;
  const value = Number(raw.trim());
  return Number.isInteger(value) && value > 0 ? value : null;
}

/** The mission/task target a Missions hash query names. */
export interface MissionTarget {
  missionId: number | null;
  taskId: number | null;
}

/** The mission/task target a Missions hash query names
 * (`#/missions?mission=1`, `#/missions?task=4`, both). This is deliberately
 * separate from [`routeFromHash`]: the route grammar keeps `view` + a
 * sub-path and drops query strings (and the App route sync rewrites the hash
 * to the canonical `#/missions`), while the App captures this target at
 * boot/hashchange and passes it to MissionsView so a cold deep link survives
 * lazy-chunk loading and the canonicalizing replaceState. */
export function missionTargetFromHash(hash: string): MissionTarget {
  return {
    missionId: positiveIdParam(hash, "mission"),
    taskId: positiveIdParam(hash, "task"),
  };
}

/** The route a location hash names; a retired route lands on its successor,
 * anything unknown on Overview. Sub-paths are URI-decoded; one that does
 * not decode, or names no Feature Map tab, is dropped. */
export function routeFromHash(hash: string): Route {
  const retired = retiredRoute(hash);
  if (retired) return retired;
  const [, head = "", rest = ""] = /^#\/([a-z]+)(?:\/([^?]*))?/.exec(hash) ?? [];
  const detail = rest ? decoded(rest) : null;
  switch (head) {
    case "fleet":
    case "agents":
    case "sessions":
    case "terminal":
      return { view: head, detail };
    case "hardware":
      return { view: "hardware", detail: queryParam(hash, "node") ?? detail };
    case "features":
      return { view: "features", detail: FEATURE_TABS.find((tab) => tab === detail) ?? null };
    default: {
      const view = PLAIN_VIEWS.find((entry) => entry === head);
      return view ? { view, detail: null } : { view: "fleet", detail: null };
    }
  }
}

/** The hash a route is written as, every view named (an exhaustive
 * switch); a sub-path is URI-encoded. `current` keeps the Show view's
 * options (`?present`, `?replay`). */
export function hashFor(route: Route, current = ""): string {
  switch (route.view) {
    case "show":
      return current.startsWith("#/show") ? current : "#/show";
    case "hardware":
      return route.detail === null ? "#/hardware" : `#/hardware?node=${encodeURIComponent(route.detail)}`;
    case "fleet":
    case "agents":
    case "sessions":
    case "terminal":
    case "features":
      return route.detail === null ? `#/${route.view}` : `#/${route.view}/${encodeURIComponent(route.detail)}`;
    case "missions":
    case "cost":
    case "scorecard":
    case "grading":
      return `#/${route.view}`;
    default: {
      const unreachable: never = route.view;
      return unreachable;
    }
  }
}
