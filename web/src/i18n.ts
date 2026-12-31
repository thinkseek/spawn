import { browserStorage, readStoredText, writeStoredText } from "./browserStorage.ts";

export const LOCALE_KEY = "spawn.locale";
export const LOCALE_CHOICES = ["zh", "en"] as const;
export type Locale = (typeof LOCALE_CHOICES)[number];
export const DEFAULT_LOCALE: Locale = "zh";

const listeners = new Set<() => void>();
let currentLocale: Locale | null = null;
let storageBound = false;

export function normalizeLocale(raw: unknown, fallback: Locale = DEFAULT_LOCALE): Locale {
  if (typeof raw !== "string") return fallback;
  const lower = raw.trim().toLowerCase();
  if (lower === "zh" || lower.startsWith("zh-") || lower.startsWith("zh_")) return "zh";
  if (lower === "en" || lower.startsWith("en-") || lower.startsWith("en_")) return "en";
  return fallback;
}

export function tr(locale: Locale, zh: string, en: string): string {
  return locale === "zh" ? zh : en;
}

export const trKey = <K extends string>(
  locale: Locale,
  table: Record<K, readonly [string, string]>,
  key: K,
): string => (Object.hasOwn(table, key) ? tr(locale, table[key][0], table[key][1]) : key);

export function getLocale(): Locale {
  return (currentLocale ??= normalizeLocale(readStoredText(browserStorage(), LOCALE_KEY), DEFAULT_LOCALE));
}

export function syncDocumentLocale(locale: Locale = getLocale()): void {
  if (typeof document !== "undefined") {
    document.documentElement.lang = locale === "zh" ? "zh-CN" : "en";
  }
}

function notifyLocaleListeners(): void {
  for (const listener of listeners) listener();
}

export function setLocale(next: Locale): void {
  const normalized = normalizeLocale(next, DEFAULT_LOCALE);
  const changed = getLocale() !== normalized;
  currentLocale = normalized;
  writeStoredText(browserStorage(), LOCALE_KEY, normalized);
  syncDocumentLocale(normalized);
  if (changed) notifyLocaleListeners();
}

function bindStorageSync(): void {
  if (storageBound || typeof window === "undefined" || typeof window.addEventListener !== "function") return;
  storageBound = true;
  window.addEventListener("storage", (event) => {
    if (event.key !== LOCALE_KEY) return;
    const next = normalizeLocale(event.newValue, DEFAULT_LOCALE);
    if (next !== currentLocale) {
      currentLocale = next;
      syncDocumentLocale(next);
      notifyLocaleListeners();
    }
  });
}

export function subscribeLocale(listener: () => void): () => void {
  bindStorageSync();
  listeners.add(listener);
  return () => listeners.delete(listener);
}

const NAV_LABELS: Record<string, readonly [string, string]> = {
  home: ["首页", "Home"],
  projects: ["项目", "Projects"],
  agents: ["对话", "Agents"],
  observe: ["观测", "Observe"],
  automation: ["自动化", "Automation"],
  settings: ["设置", "Settings"],
  fleet: ["首页", "Home"],
  inbox: ["待处理", "Inbox"],
  graft: ["Graft 监控", "Graft Monitor"],
  missions: ["项目", "Projects"],
  features: ["能力地图", "Feature Map"],
  cost: ["费用", "Cost"],
  hardware: ["硬件监控", "Hardware"],
  subscriptions: ["订阅中心", "Subscriptions"],
  sessions: ["会话", "Sessions"],
  terminal: ["独立终端", "Terminal"],
  grading: ["评级", "Grading"],
  scorecard: ["评分卡", "Scorecard"],
  show: ["拓扑大屏", "Topology"],
};

export function navLabel(id: string, locale: Locale): string {
  const entry = Object.hasOwn(NAV_LABELS, id) ? NAV_LABELS[id] : undefined;
  return entry ? tr(locale, entry[0], entry[1]) : id;
}
