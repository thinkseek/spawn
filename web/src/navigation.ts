// Five-entry navigation taxonomy and hash routing for the Spawn web console.
import type { Locale } from "./i18n.ts";

export type NavView =
  | "fleet"
  | "inbox"
  | "graft"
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
  | "show"
  | "push";

export type PrimaryEntryId = "home" | "projects" | "agents" | "observe" | "settings";

export interface PrimaryNavEntry {
  id: PrimaryEntryId;
  defaultView: NavView;
  views: readonly NavView[];
  description: Record<Locale, string>;
}

export const FIVE_ENTRIES: readonly PrimaryNavEntry[] = [
  {
    id: "home",
    defaultView: "fleet",
    views: ["fleet", "inbox", "graft"],
    description: {
      zh: "系统状态、待处理中心与活跃执行总览",
      en: "System health, focused action inbox and live fleet overview",
    },
  },
  {
    id: "projects",
    defaultView: "missions",
    views: ["missions", "features"],
    description: {
      zh: "项目进度、交付物、能力拓扑与验证证据",
      en: "Project progress, deliverables, capabilities and verification evidence",
    },
  },
  {
    id: "agents",
    defaultView: "agents",
    views: ["agents", "sessions", "terminal"],
    description: {
      zh: "实时 Agent 对话、交互终端与会话调用链",
      en: "Live agent conversations, interactive terminal and session traces",
    },
  },
  {
    id: "observe",
    defaultView: "hardware",
    views: ["hardware", "scorecard", "grading", "cost", "automation"],
    description: {
      zh: "硬件遥测、系统评分卡、模型评估路由、费用与自动化执行记录",
      en: "Hardware telemetry, scorecard, evaluator & routing, cost and automation runs",
    },
  },
  {
    id: "settings",
    defaultView: "settings",
    views: ["settings"],
    description: {
      zh: "只读订阅凭据、策略与访问控制",
      en: "Read-only subscription credentials, policies and access control",
    },
  },
];

export type SettingsTab = "subscriptions" | "policies";
export const SETTINGS_TABS: readonly SettingsTab[] = ["subscriptions", "policies"];

export const primaryEntryOf = (view: NavView): PrimaryEntryId | null =>
  FIVE_ENTRIES.find((e) => e.views.includes(view))?.id ?? null;

export const ALL_NAV_VIEWS: readonly NavView[] = FIVE_ENTRIES.flatMap((e) =>
  e.views.filter((v) => v !== "terminal"),
);

export const RETIRED_ROUTES: ReadonlyArray<{ hash: string; view: NavView; detail: string | null }> =
  [
    { hash: "#/rsi", view: "missions", detail: null },
    { hash: "#/coverage", view: "features", detail: "coverage" },
    { hash: "#/alerts", view: "inbox", detail: null },
    { hash: "#/storage", view: "hardware", detail: null },
  ];

export function retiredRoute(hash: string): Route | null {
  const hit = RETIRED_ROUTES.find(
    (e) => hash === e.hash || hash.startsWith(`${e.hash}/`) || hash.startsWith(`${e.hash}?`),
  );
  return hit ? { view: hit.view, detail: hit.detail } : null;
}

export interface Route {
  view: NavView;
  detail: string | null;
}

const PLAIN_VIEWS = ["graft", "missions", "automation", "cost", "grading", "show", "push"] as const;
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
    return raw?.trim() || null;
  } catch {
    return null;
  }
}

function positiveIdParam(hash: string, key: string): number | null {
  const raw = queryParam(hash, key);
  const value = raw === null ? NaN : Number(raw);
  return Number.isInteger(value) && value > 0 ? value : null;
}

function safeInternalHash(raw: string | null): string | null {
  const trimmed = raw?.trim() ?? "";
  return trimmed.startsWith("#/") && trimmed.length <= 512 && !/[\r\n\0]/.test(trimmed)
    ? trimmed
    : null;
}

export interface RouteContext {
  missionId: number | null;
  taskId: number | null;
  from: string | null;
}
export interface MissionTarget {
  missionId: number | null;
  taskId: number | null;
}

export const routeContextFromHash = (hash: string): RouteContext => ({
  missionId: positiveIdParam(hash, "mission"),
  taskId: positiveIdParam(hash, "task"),
  from: safeInternalHash(queryParam(hash, "from")),
});

export type GradingTab = "rsi" | "models" | "replay";
export const GRADING_TABS: readonly GradingTab[] = ["rsi", "models", "replay"];

export function gradingTabFromHash(hash: string): GradingTab {
  const explicit = GRADING_TABS.find((t) => t === queryParam(hash, "tab"));
  if (explicit) return explicit;
  return positiveIdParam(hash, "task") !== null ? "replay" : "rsi";
}

export function gradingHashForTab(tab: GradingTab, currentHash = ""): string {
  const params = new URLSearchParams();
  if (tab !== "rsi") params.set("tab", tab);
  const { missionId, taskId, from } = routeContextFromHash(currentHash);
  if (missionId !== null) params.set("mission", String(missionId));
  if (taskId !== null) params.set("task", String(taskId));
  if (from !== null) params.set("from", from);
  const qs = params.toString();
  return qs ? `#/grading?${qs}` : "#/grading";
}

export function missionTargetFromHash(hash: string): MissionTarget {
  const { missionId, taskId } = routeContextFromHash(hash);
  return { missionId, taskId };
}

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
  if (
    !onNavigate ||
    event.metaKey ||
    event.ctrlKey ||
    event.shiftKey ||
    event.altKey ||
    event.button !== 0
  )
    return;
  event.preventDefault();
  onNavigate(hash);
}

const setPositiveParam = (params: URLSearchParams, key: string, value: number | null | undefined) => {
  if (value === undefined) return;
  if (value !== null && Number.isInteger(value) && value > 0) params.set(key, String(value));
  else params.delete(key);
};

export function withRouteContext(baseHash: string, ctx: Partial<RouteContext>): string {
  const qIdx = baseHash.indexOf("?");
  const path = qIdx >= 0 ? baseHash.slice(0, qIdx) : baseHash;
  const params = new URLSearchParams(qIdx >= 0 ? baseHash.slice(qIdx + 1) : "");
  setPositiveParam(params, "mission", ctx.missionId);
  setPositiveParam(params, "task", ctx.taskId);
  if (ctx.from !== undefined) {
    const safe = safeInternalHash(ctx.from);
    if (safe) params.set("from", safe);
    else params.delete("from");
  }
  const qs = params.toString();
  return qs ? `${path}?${qs}` : path;
}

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
      if (detail?.startsWith("sessions/"))
        return { view: "sessions", detail: detail.slice(9) || null };
      return {
        view: "agents",
        detail: queryParam(hash, "terminal") ?? (detail === "agents" ? null : detail),
      };
    case "subscriptions":
    case "policies":
      return { view: "settings", detail: head };
    case "settings":
      if (detail === "cost") return { view: "cost", detail: null };
      if (detail === "hardware") return { view: "hardware", detail: queryParam(hash, "node") };
      return { view: "settings", detail: SETTINGS_TABS.find((t) => t === detail) ?? null };
    case "agents":
      return { view: "agents", detail: queryParam(hash, "terminal") ?? detail };
    case "fleet":
    case "inbox":
    case "sessions":
    case "terminal":
      return { view: head, detail };
    case "hardware":
      return { view: "hardware", detail: queryParam(hash, "node") ?? detail };
    case "features":
      return { view: "features", detail: FEATURE_TABS.find((t) => t === detail) ?? null };
    case "scorecard":
      return { view: "scorecard", detail: queryParam(hash, "feature") ?? detail };
    default: {
      const view = PLAIN_VIEWS.find((v) => v === head);
      return { view: view ?? "fleet", detail: null };
    }
  }
}

export function hashFor(route: Route, current = ""): string {
  let base: string;
  switch (route.view) {
    case "show":
      return current.startsWith("#/show") ? current : "#/show";
    case "push":
      return current.startsWith("#/push") ? current : "#/push";
    case "hardware":
      base =
        route.detail === null
          ? "#/hardware"
          : `#/hardware?node=${encodeURIComponent(route.detail)}`;
      break;
    case "agents":
      base =
        route.detail === null
          ? "#/agents"
          : `#/agents?terminal=${encodeURIComponent(route.detail)}`;
      break;
    case "sessions":
      base = route.detail !== null ? `#/sessions/${encodeURIComponent(route.detail)}` : "#/sessions";
      if (!route.detail && routeFromHash(current).view === "sessions" && queryParam(current, "tab") === "archive") {
        const params = new URLSearchParams({ tab: "archive" });
        for (const key of ["node", "source"]) {
          const value = queryParam(current, key);
          if (value) params.set(key, value);
        }
        base += `?${params}`;
      }
      break;
    case "fleet":
    case "inbox":
    case "terminal":
    case "features":
    case "settings":
      base =
        route.detail === null
          ? `#/${route.view}`
          : `#/${route.view}/${encodeURIComponent(route.detail)}`;
      break;
    case "scorecard":
      base =
        route.detail === null
          ? "#/scorecard"
          : `#/scorecard?feature=${encodeURIComponent(route.detail)}`;
      break;
    case "cost":
      base =
        routeFromHash(current).view === "cost" && queryParam(current, "tab") === "roi"
          ? "#/cost?tab=roi"
          : "#/cost";
      break;
    case "grading":
      base = gradingHashForTab(gradingTabFromHash(current), current);
      break;
    case "graft":
    case "missions":
    case "automation":
      base = `#/${route.view}`;
      break;
    default: {
      const unreachable: never = route.view;
      return unreachable;
    }
  }
  if (!current) return base;
  const parsed = routeFromHash(current);
  return parsed.view === route.view && parsed.detail === route.detail
    ? withRouteContext(base, routeContextFromHash(current))
    : base;
}
