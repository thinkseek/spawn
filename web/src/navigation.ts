/** Five-entry navigation taxonomy and hash routing for the Spawn web console.
 *
 * Daily work lives in five primary entries:
 *   1. Home (`home` → `fleet`)
 *   2. Projects (`projects` → `missions`, `features`)
 *   3. Chat (`chat` → `agents`, `sessions`, `terminal`)
 *   4. Automation (`automation` → real task lines & run records)
 *   5. Settings (`settings` → subscriptions, policies, `cost`, `hardware`)
 *
 * Every legacy hash (`#/fleet`, `#/missions`, `#/features`, `#/agents`,
 * `#/sessions`, `#/cost`, `#/hardware`, `#/scorecard`, `#/grading`, plus
 * retired hashes `#/rsi`, `#/coverage`, `#/alerts`, `#/storage`) and deep
 * link (`?mission=`, `?task=`, `?node=`, `?from=`) continues to resolve to
 * its original object cleanly. Show (`#/show?present`) stays unlisted. */

import type { Locale } from "./i18n.ts";

export type NavView =
  | "fleet"
  | "missions"
  | "agents"
  | "features"
  | "automation"
  | "settings"
  | "cost"
  | "hardware"
  | "scorecard"
  | "grading"
  | "sessions"
  | "terminal"
  | "show";

/** The five daily-work top-level navigation entries (issue #738). */
export type PrimaryEntryId = "home" | "projects" | "chat" | "automation" | "settings";

export interface PrimaryNavEntry {
  id: PrimaryEntryId;
  defaultView: NavView;
  views: readonly NavView[];
  description: Record<Locale, string>;
}

/** Ordered five-entry sidebar / drawer taxonomy. */
export const FIVE_ENTRIES: readonly PrimaryNavEntry[] = [
  {
    id: "home",
    defaultView: "fleet",
    views: ["fleet"],
    description: { zh: "系统状态、待处理事项与活跃执行总览", en: "System health, pending decisions and live fleet overview" },
  },
  {
    id: "projects",
    defaultView: "missions",
    views: ["missions", "features"],
    description: { zh: "项目进度、交付物、能力拓扑与验证证据", en: "Project progress, deliverables, capabilities and verification evidence" },
  },
  {
    id: "chat",
    defaultView: "agents",
    views: ["agents", "sessions", "terminal"],
    description: { zh: "实时 Agent 对话、交互终端与会话调用链", en: "Live agent conversations, interactive terminal and session traces" },
  },
  {
    id: "automation",
    defaultView: "automation",
    views: ["automation"],
    description: { zh: "运行中的任务线、常驻循环与执行记录", en: "Active task lines, resident loops and execution records" },
  },
  {
    id: "settings",
    defaultView: "settings",
    views: ["settings", "cost", "hardware", "scorecard", "grading"],
    description: { zh: "订阅、策略、费用、硬件与系统诊断", en: "Subscriptions, policies, cost, hardware and diagnostics" },
  },
];

/** Settings sub-tabs. `subscriptions` is answered by the dedicated
 * SubscriptionsView (mounted under the Settings primary entry); `policies`
 * is the SettingsView access/project-policy page. */
export type SettingsTab = "subscriptions" | "policies";
export const SETTINGS_TABS: readonly SettingsTab[] = ["subscriptions", "policies"];

/** Which of the five top-level entries owns `view` (`show` is unlisted). */
export function primaryEntryOf(view: NavView): PrimaryEntryId | null {
  const hit = FIVE_ENTRIES.find((entry) => entry.views.includes(view));
  return hit ? hit.id : null;
}

/** Engineering diagnostics reachable from detail views and Settings. */
export const DIAGNOSTIC_VIEWS: readonly NavView[] = ["scorecard", "grading"];

const DIAGNOSTIC_SET = new Set<NavView>(DIAGNOSTIC_VIEWS);

/** All navigable views listed in CommandPalette, derived directly from FIVE_ENTRIES. */
export const ALL_NAV_VIEWS: readonly NavView[] = FIVE_ENTRIES.flatMap((entry) =>
  entry.views.filter((view) => view !== "terminal"),
);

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

/** Returns true when `view` is a diagnostic view (Scorecard / Grading). */
export function isDiagnosticView(view: NavView): boolean {
  return DIAGNOSTIC_SET.has(view);
}

/** Where the page is: a view and its sub-path (the agent open on Overview,
 * the terminal address on Agents, the session on Sessions, `coverage` on the
 * Feature Map, `subscriptions`/`policies` on Settings). */
export interface Route {
  view: NavView;
  detail: string | null;
}

/** Views whose route carries no sub-path. */
const PLAIN_VIEWS = ["missions", "automation", "cost", "scorecard", "grading", "show"] as const;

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

/** Accept only internal `#/...` hashes for back-path links (never external URLs). */
function safeInternalHash(raw: string | null): string | null {
  if (raw === null) return null;
  const trimmed = raw.trim();
  if (!trimmed.startsWith("#/") || trimmed.length > 512) return null;
  if (/[\r\n\0]/.test(trimmed)) return null;
  return trimmed;
}

/** Project context and return path carried across views in hash query params. */
export interface RouteContext {
  missionId: number | null;
  taskId: number | null;
  from: string | null;
}

/** The mission/task target a Missions hash query names. */
export interface MissionTarget {
  missionId: number | null;
  taskId: number | null;
}

/** Parse `?mission=`, `?task=`, and safe `?from=` from a hash string. */
export function routeContextFromHash(hash: string): RouteContext {
  return {
    missionId: positiveIdParam(hash, "mission"),
    taskId: positiveIdParam(hash, "task"),
    from: safeInternalHash(queryParam(hash, "from")),
  };
}

/** The mission/task target a Missions hash query names (`#/missions?mission=1`, `#/missions?task=4`). */
export function missionTargetFromHash(hash: string): MissionTarget {
  const ctx = routeContextFromHash(hash);
  return { missionId: ctx.missionId, taskId: ctx.taskId };
}

/** Intercept an unmodified primary-button click on an internal `#/...` link
 * and delegate to `onNavigate` (leaving modified/middle clicks to the browser). */
export function handleHashLinkClick(
  event: {
    metaKey: boolean;
    ctrlKey: boolean;
    shiftKey: boolean;
    altKey: boolean;
    button: number;
    preventDefault(): void;
  },
  hash: string,
  onNavigate?: (hash: string) => void,
): void {
  if (!onNavigate || event.metaKey || event.ctrlKey || event.shiftKey || event.altKey || event.button !== 0) return;
  event.preventDefault();
  onNavigate(hash);
}

/** Attach non-null project context / back-path query params to a canonical `#/...` hash. */
export function withRouteContext(baseHash: string, ctx: Partial<RouteContext>): string {
  const qIdx = baseHash.indexOf("?");
  const path = qIdx >= 0 ? baseHash.slice(0, qIdx) : baseHash;
  const params = new URLSearchParams(qIdx >= 0 ? baseHash.slice(qIdx + 1) : "");
  if (ctx.missionId !== undefined) {
    if (ctx.missionId !== null && Number.isInteger(ctx.missionId) && ctx.missionId > 0) {
      params.set("mission", String(ctx.missionId));
    } else {
      params.delete("mission");
    }
  }
  if (ctx.taskId !== undefined) {
    if (ctx.taskId !== null && Number.isInteger(ctx.taskId) && ctx.taskId > 0) {
      params.set("task", String(ctx.taskId));
    } else {
      params.delete("task");
    }
  }
  if (ctx.from !== undefined) {
    const safe = safeInternalHash(ctx.from);
    if (safe) params.set("from", safe);
    else params.delete("from");
  }
  const qs = params.toString();
  return qs ? `${path}?${qs}` : path;
}

/** The route a location hash names; a retired or semantic alias route lands
 * on its live view, anything unknown on Home (`fleet`). Sub-paths are
 * URI-decoded; one that does not decode, or names no valid tab, is dropped. */
export function routeFromHash(hash: string): Route {
  const retired = retiredRoute(hash);
  if (retired) return retired;
  const [, head = "", rest = ""] = /^#\/([a-z]+)(?:\/([^?]*))?/.exec(hash) ?? [];
  const detail = rest ? decoded(rest) : null;
  switch (head) {
    case "home":
      return { view: "fleet", detail };
    case "projects":
      if (detail === "features") return { view: "features", detail: null };
      if (detail === "coverage") return { view: "features", detail: "coverage" };
      return { view: "missions", detail: null };
    case "chat":
      if (detail === "sessions") return { view: "sessions", detail: null };
      if (detail && detail.startsWith("sessions/")) {
        const sid = detail.slice("sessions/".length);
        return { view: "sessions", detail: sid || null };
      }
      if (detail === "agents") return { view: "agents", detail: null };
      return { view: "agents", detail };
    case "subscriptions":
      return { view: "settings", detail: "subscriptions" };
    case "policies":
      return { view: "settings", detail: "policies" };
    case "settings":
      if (detail === "cost") return { view: "cost", detail: null };
      if (detail === "hardware") return { view: "hardware", detail: queryParam(hash, "node") };
      return { view: "settings", detail: SETTINGS_TABS.find((tab) => tab === detail) ?? null };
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
 * options (`?present`, `?replay`) and preserves valid deep-link query params
 * (`?mission=`, `?task=`, `?from=`) for the same route across refresh. */
export function hashFor(route: Route, current = ""): string {
  let base: string;
  switch (route.view) {
    case "show":
      return current.startsWith("#/show") ? current : "#/show";
    case "hardware":
      base = route.detail === null ? "#/hardware" : `#/hardware?node=${encodeURIComponent(route.detail)}`;
      break;
    case "fleet":
    case "agents":
    case "sessions":
    case "terminal":
    case "features":
    case "settings":
      base = route.detail === null ? `#/${route.view}` : `#/${route.view}/${encodeURIComponent(route.detail)}`;
      break;
    case "missions":
    case "automation":
    case "cost":
    case "scorecard":
    case "grading":
      base = `#/${route.view}`;
      break;
    default: {
      const unreachable: never = route.view;
      return unreachable;
    }
  }
  if (!current) return base;
  const parsed = routeFromHash(current);
  if (parsed.view !== route.view || parsed.detail !== route.detail) return base;
  return withRouteContext(base, routeContextFromHash(current));
}
