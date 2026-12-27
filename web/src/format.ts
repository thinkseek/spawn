import type { Locale } from "./i18n.ts";

export const formatDecimal = (value: number | null, digits = 3): string =>
  value === null || !Number.isFinite(value)
    ? "—"
    : value.toLocaleString("en-US", { maximumFractionDigits: digits });

export const formatPct = (pct: number | null | undefined): string =>
  pct == null || !Number.isFinite(pct) ? "—" : `${pct.toFixed(1)}%`;

const pad2 = (value: number) => String(value).padStart(2, "0");

const validTs = (ms: number | null | undefined): ms is number =>
  ms != null && Number.isFinite(ms) && ms > 0;

export function relativeTime(ms: number | null | undefined, locale: Locale = "en", now = Date.now()): string {
  if (!validTs(ms)) return "—";
  const zh = locale === "zh";
  const delta = now - ms;
  const future = delta < -999;
  const seconds = Math.floor(Math.abs(delta) / 1000);
  if (seconds < 1) return zh ? "刚刚" : "just now";
  const fmt = (n: number, zhUnit: string, enUnit: string) =>
    future
      ? (zh ? `${n}${zhUnit}后` : `in ${n}${enUnit}`)
      : (zh ? `${n}${zhUnit}前` : `${n}${enUnit} ago`);
  if (seconds < 60) return fmt(seconds, "秒", "s");
  const minutes = Math.floor(seconds / 60);
  if (minutes < 60) return fmt(minutes, "分钟", "m");
  const hours = Math.floor(minutes / 60);
  if (hours < 24) return fmt(hours, "小时", "h");
  const days = Math.floor(hours / 24);
  return fmt(days, "天", "d");
}

export function sinceText(ms: number | null | undefined, locale: Locale = "en"): string {
  const said = relativeTime(ms, locale);
  return locale === "zh" ? said.replace(/前$/, "") : said.replace(/ ago$/, "");
}

export function clockTime(ms: number | null | undefined): string {
  if (!validTs(ms)) return "—";
  const d = new Date(ms);
  return `${pad2(d.getHours())}:${pad2(d.getMinutes())}:${pad2(d.getSeconds())}`;
}

export function formatDuration(ms: number | null | undefined): string {
  if (ms == null || !Number.isFinite(ms)) return "—";
  if (ms < 1_000) return `${Math.round(ms)}ms`;
  const seconds = ms / 1_000;
  if (seconds < 60) return `${seconds.toFixed(1)}s`;
  const minutes = Math.floor(seconds / 60);
  if (minutes < 60) return `${minutes}m ${Math.round(seconds % 60)}s`;
  return `${Math.floor(minutes / 60)}h ${minutes % 60}m`;
}

export function stageDuration(ms: number | null | undefined): string {
  if (ms == null || !Number.isFinite(ms) || ms < 0) return "";
  const seconds = Math.round(ms / 1_000);
  if (seconds < 60) return `+${seconds}s`;
  const minutes = Math.floor(seconds / 60);
  if (minutes < 10) return seconds % 60 === 0 ? `+${minutes}m` : `+${minutes}m ${seconds % 60}s`;
  if (minutes < 60) return `+${minutes}m`;
  const hours = Math.floor(minutes / 60);
  return minutes % 60 === 0 ? `+${hours}h` : `+${hours}h ${minutes % 60}m`;
}

export function localDateTime(ms: number | null | undefined, seconds = false): string {
  if (!validTs(ms)) return "—";
  const d = new Date(ms);
  const day = `${d.getFullYear()}-${pad2(d.getMonth() + 1)}-${pad2(d.getDate())}`;
  const time = `${pad2(d.getHours())}:${pad2(d.getMinutes())}${seconds ? `:${pad2(d.getSeconds())}` : ""}`;
  return `${day} ${time}`;
}

export function utcDateTime(ms: number | null | undefined): string {
  if (!validTs(ms)) return "—";
  return `${new Date(ms).toISOString().slice(0, 19).replace("T", " ")} UTC`;
}

export function absoluteTitle(ms: number | null | undefined, locale: Locale = "en"): string | undefined {
  if (!validTs(ms)) return undefined;
  return `${localDateTime(ms, true)} ${locale === "zh" ? "本地" : "local"} · ${utcDateTime(ms)}`;
}

const STEPS: ReadonlyArray<[number, string]> = [
  [1e3, "K"],
  [1e6, "M"],
  [1e9, "B"],
];

export function compactCount(value: number): string {
  const n = Number.isFinite(value) ? Math.abs(value) : 0;
  const sign = Number.isFinite(value) && value < 0 ? "-" : "";
  const whole = Math.round(n);
  if (whole < 1000) return `${sign}${whole}`;
  let said = "";
  for (const [size, letter] of STEPS) {
    const scaled = n / size;
    const rounded = scaled < 10 ? Math.round(scaled * 10) / 10 : Math.round(scaled);
    said = `${rounded < 10 ? rounded.toFixed(1) : String(rounded)}${letter}`;
    if (rounded < 1000) break;
  }
  return `${sign}${said}`;
}
