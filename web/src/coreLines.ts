// Pure view model for `GET /api/core-lines`.
import { storageSize } from "./resources.ts";

export type CoreUnit =
  | "bytes"
  | "bytes_per_day"
  | "days"
  | "count"
  | "ratio"
  | "ms"
  | "share"
  | "usd";
export interface CoreRange {
  min?: number;
  max?: number;
}
export interface CoreOwnedScratch {
  agent: string;
  objective: string;
  bytes: number;
  folders: number;
  leased: number;
}
export interface CoreMissionFigure {
  mission: number;
  value: number | null;
  n: number;
  live_at_landing: number;
}
export interface CoreJudged {
  fired: number;
  judged: number;
  unjudged: number;
}
export interface CoreTrendPoint {
  day: string;
  value: number;
}
export interface CoreDrillResult {
  at_ms: number | null;
  ok: boolean;
  reason: string;
}
export interface CoreDrill {
  name: string;
  source: string | null;
  passed_at_ms: number | null;
  last?: CoreDrillResult | null;
}
export interface CoreClaimed {
  path: string;
  agent: string;
  objective: string;
  created_ms: number;
  lease_until_ms: number;
  bytes: number | null;
  build_bytes: number;
  landed: boolean | null;
}
export interface CoreFigure {
  key: string;
  name: string;
  unit: CoreUnit | string;
  value: number | null;
  range: CoreRange | null;
  state: "in" | "out" | "no_range" | "not_collected" | "not_measured_yet" | string;
  line?: string;
  trend?: CoreTrendPoint[];
  measuring_since_ms?: number | null;
  window?: string;
  store?: string;
  judged?: CoreJudged;
  by_mission?: CoreMissionFigure[];
  target?: number;
  of?: number;
  range_note?: string;
  basis?: string | null;
  by_owner?: CoreOwnedScratch[] | null;
}
export interface CoreLine {
  line: string;
  north_star: CoreFigure;
  guardrails: CoreFigure[];
  readings?: CoreFigure[];
}
export interface CoreLinesAnswer {
  lines: CoreLine[];
  ranges_file: string | null;
  ranges_error: string | null;
  ignored_ranges: Array<{ key: string; reason: string }>;
  alert_figures?: CoreFigure[];
  diagnostics?: CoreFigure[];
  drills?: CoreDrill[];
  scratch?: { claimed?: CoreClaimed[] };
}
export interface CoreMark {
  name: string;
  value: string;
  range: string;
  target?: string;
  tone: "plain" | "warning" | "muted";
}

const WEEK_MS = 7 * 86_400_000;
const LINE_NAMES: Record<string, string> = {
  storage: "Storage",
  performance: "Performance",
  sustainability: "Sustainability",
  observability: "Observability",
  recoverability: "Recoverability",
};
const LINE_NAMES_ZH: Record<string, string> = {
  storage: "存储",
  performance: "性能",
  sustainability: "可持续性",
  observability: "可观测性",
  recoverability: "可恢复性",
};
const GROUPED = new Intl.NumberFormat("en-US", { maximumFractionDigits: 0 });
const USD = new Intl.NumberFormat("en-US", { style: "currency", currency: "USD" });
const finite = (v: unknown): number | null =>
  typeof v === "number" && Number.isFinite(v) ? v : null;
const two = (n: number) => String(n).padStart(2, "0");

export function sinceWords(ms: number): string {
  const at = new Date(ms);
  return `${two(at.getMonth() + 1)}-${two(at.getDate())} ${two(at.getHours())}:${two(at.getMinutes())}`;
}

export function spanWords(ms: number): string {
  if (Math.abs(ms) < 60_000) return `${Math.round(ms / 1000)} s`;
  const minutes = Math.round(ms / 60_000);
  if (minutes < 60) return `${minutes} min`;
  const hours = Math.floor(minutes / 60);
  const rest = minutes % 60;
  return rest === 0 ? `${GROUPED.format(hours)} h` : `${GROUPED.format(hours)} h ${rest} min`;
}

export function unitWords(unit: string, value: number, locale: "zh" | "en" = "en"): string {
  const zh = locale === "zh";
  switch (unit) {
    case "bytes":
      return storageSize(value);
    case "bytes_per_day":
      return zh ? `${storageSize(value)}/天` : `${storageSize(value)} a day`;
    case "days":
      return zh ? `${GROUPED.format(value)} 天` : `${GROUPED.format(value)} days`;
    case "ratio":
      return Math.abs(value) < 1 ? `${Number(value.toPrecision(2))}` : `${value.toFixed(1)}×`;
    case "ms":
      return spanWords(value);
    case "share":
      return `${(value * 100).toFixed(1)}%`;
    case "usd":
      return USD.format(value);
    default:
      return GROUPED.format(value);
  }
}

function boundWords(unit: string, bound: number, locale: "zh" | "en" = "en"): string {
  if ((unit === "bytes" || unit === "bytes_per_day") && bound !== 0 && bound % 1e6 === 0) {
    const size = Math.abs(bound) >= 1e9 ? `${bound / 1e9} GB` : `${bound / 1e6} MB`;
    return unit === "bytes_per_day" ? (locale === "zh" ? `${size}/天` : `${size} a day`) : size;
  }
  return unitWords(unit, bound, locale);
}

export function rangeWords(
  unit: string,
  range: CoreRange | null | undefined,
  locale: "zh" | "en" = "en",
): string {
  const min = finite(range?.min);
  const max = finite(range?.max);
  if (min !== null && max !== null)
    return locale === "zh"
      ? `${boundWords(unit, min, locale)} – ${boundWords(unit, max, locale)}`
      : `between ${boundWords(unit, min, locale)} and ${boundWords(unit, max, locale)}`;
  if (min !== null)
    return locale === "zh" ? `≥ ${boundWords(unit, min, locale)}` : `${boundWords(unit, min, locale)} or more`;
  if (max !== null)
    return locale === "zh" ? `≤ ${boundWords(unit, max, locale)}` : `${boundWords(unit, max, locale)} or less`;
  return locale === "zh" ? "未设阈值" : "no range set";
}

export function drillMark(raw: Partial<CoreDrill> | null | undefined, now: number) {
  const name = typeof raw?.name === "string" ? raw.name : "";
  const source = typeof raw?.source === "string" && raw.source !== "" ? raw.source : null;
  const passed = finite(raw?.passed_at_ms);
  const mk = (text: string, tone: "plain" | "warning" | "muted", detail = "") => ({
    name,
    text,
    tone,
    detail,
  });
  if (source === null) return mk("no drill", "muted");
  const ago = (at: number) => `${sinceWords(at)} (${spanWords(Math.max(0, now - at))} ago)`;
  const last = raw?.last;
  if (last && typeof last === "object" && last.ok === false) {
    const failedAt = finite(last.at_ms);
    const failed = failedAt === null ? "failed (time unknown)" : `failed ${ago(failedAt)}`;
    return mk(
      `${failed}; ${passed === null ? "never passed" : `last passed ${ago(passed)}`}`,
      "warning",
      typeof last.reason === "string" ? last.reason : "",
    );
  }
  if (passed === null) return mk("never passed", "warning");
  return mk(`passed ${ago(passed)}`, now - passed <= WEEK_MS ? "plain" : "warning");
}

export function scratchMark(raw: Partial<CoreClaimed> | null | undefined, now: number) {
  const agent = typeof raw?.agent === "string" ? raw.agent : "";
  const objective = typeof raw?.objective === "string" ? raw.objective : "";
  const created = finite(raw?.created_ms);
  const lease = finite(raw?.lease_until_ms);
  const leased = lease !== null && lease > now;
  const landed =
    raw?.landed === true ? "landed" : raw?.landed === false ? "not landed" : "landing not read";
  const bytes = finite(raw?.bytes);
  const build = storageSize(finite(raw?.build_bytes) ?? 0);
  const tone: "plain" | "warning" = raw?.landed === true && !leased ? "warning" : "plain";
  return {
    name: `${agent} · ${objective}`,
    text: [
      bytes === null
        ? `build ${build} (not walked whole while leased)`
        : `${storageSize(bytes)} (build ${build})`,
      `${created === null ? "?" : spanWords(Math.max(0, now - created))} old`,
      leased ? `lease until ${sinceWords(lease)}` : "lease ended",
      landed,
    ].join(" · "),
    tone,
    detail: typeof raw?.path === "string" ? raw.path : "",
  };
}

export function landedScratchMark(raw: Partial<CoreOwnedScratch> | null | undefined) {
  const folders = finite(raw?.folders) ?? 0;
  const leased = finite(raw?.leased) ?? 0;
  const parts = [
    unitWords("bytes", finite(raw?.bytes) ?? 0),
    `${folders} ${folders === 1 ? "folder" : "folders"}`,
  ];
  if (leased > 0) parts.push(`${leased} leased, build only`);
  return {
    name: `${typeof raw?.agent === "string" ? raw.agent : ""} · ${typeof raw?.objective === "string" ? raw.objective : ""}`,
    text: parts.join(" · "),
  };
}

export function missionMark(raw: Partial<CoreMissionFigure> | null | undefined) {
  const mission = finite(raw?.mission);
  const value = finite(raw?.value);
  const n = finite(raw?.n) ?? 0;
  const live =
    value === null ? `${n} live, too few for a median` : `${spanWords(value)} (${n} live)`;
  const landed = n > 0 && (finite(raw?.live_at_landing) ?? 0) === n;
  const tone: "plain" | "muted" = landed ? "muted" : "plain";
  return {
    name: `mission ${mission === null ? "?" : mission}`,
    text: landed ? `${live} · live when landed (no deploy ships it)` : live,
    tone,
  };
}

function windowWords(window: unknown): string {
  if (typeof window !== "string" || !window) return "";
  const hours = /^(\d+)h$/.exec(window);
  if (hours) return ` (last ${hours[1]} h)`;
  const days = /^(\d+)d$/.exec(window);
  if (days) return ` (last ${days[1]} ${days[1] === "1" ? "day" : "days"})`;
  return ` (${window})`;
}

function judgedWords(judged: unknown): string {
  if (typeof judged !== "object" || judged === null) return "";
  const c = judged as Partial<CoreJudged>;
  const [fired, done, unjudged] = [finite(c.fired), finite(c.judged), finite(c.unjudged)];
  return fired === null || done === null || unjudged === null
    ? ""
    : ` (${done} judged, ${unjudged} unjudged of ${fired})`;
}

const TURNED: Record<string, [string, string]> = {
  "storage.disk_fall": [" lost ", " gained "],
  "storage.grew_most": [" grew most", " shrank least"],
};
const GAINED_OVER_THE_DAY: [string, string] = [" lost a day", " gained over the last day"];

function turning(
  figure: Partial<CoreFigure>,
  name: string,
  signed: number | null,
): { words: [string, string]; basis: boolean } | null {
  if (
    typeof figure.key !== "string" ||
    !Object.hasOwn(TURNED, figure.key) ||
    signed === null ||
    signed >= 0
  )
    return null;
  const day = figure.key === "storage.disk_fall" && figure.basis === "day";
  const words = day ? GAINED_OVER_THE_DAY : TURNED[figure.key];
  return name.includes(words[0]) ? { words, basis: !day } : null;
}

function mark(raw: unknown, locale: "zh" | "en" = "en"): CoreMark {
  const zh = locale === "zh";
  const f = (typeof raw === "object" && raw !== null ? raw : {}) as Partial<CoreFigure>;
  const unit = typeof f.unit === "string" ? f.unit : "count";
  const signed = finite(f.value);
  const ownName = typeof f.name === "string" ? f.name : String(f.key ?? "");
  const turn = turning(f, ownName, signed);
  const value = turn && signed !== null ? Math.abs(signed) : signed;
  const baseName = turn ? ownName.replace(turn.words[0], turn.words[1]) : ownName;
  const since = finite(f.measuring_since_ms);
  const of = finite(f.of);
  const target = finite(f.target);
  const held = typeof f.range_note === "string" && f.range_note !== "" ? f.range_note : null;
  const store = typeof f.store === "string" && f.store !== "" ? `: ${f.store}` : "";
  const basis =
    turn === null || turn.basis
      ? f.basis === "fit"
        ? zh
          ? "（近 7 天拟合）"
          : " (the week's fit)"
        : f.basis === "day"
          ? zh
            ? "（近 24h 变化）"
            : " (the last day's fall)"
          : ""
      : "";
  const said: CoreMark = {
    name: `${baseName}${windowWords(f.window)}${store}${basis}${judgedWords(f.judged)}`,
    value:
      value !== null
        ? `${unitWords(unit, value, locale)}${of !== null ? (zh ? ` / ${GROUPED.format(of)}` : ` of ${GROUPED.format(of)}`) : ""}`
        : f.state === "not_measured_yet"
          ? zh
            ? "尚未采样"
            : "not measured yet"
          : since !== null
            ? zh
              ? `自 ${sinceWords(since)} 起统计`
              : `measuring since ${sinceWords(since)}`
            : zh
              ? "尚未采集"
              : "not collected yet",
    range: held ?? rangeWords(unit, f.range, locale),
    tone: f.state === "in" ? "plain" : f.state === "out" ? "warning" : "muted",
  };
  if (target !== null) said.target = `${zh ? "目标" : "target"} ${boundWords(unit, target, locale)}`;
  return said;
}

function pendingWords(
  entry: { key?: unknown; reason?: unknown } | null | undefined,
  names: Map<string, string>,
): string {
  const key = String(entry?.key ?? "");
  const urlFile = "storage.test_database_url_files.";
  if (key.startsWith(urlFile))
    return `test database URL file ${key.slice(urlFile.length)} not used: ${String(entry?.reason ?? "refused")}`;
  const known = names.get(key);
  const reason = typeof entry?.reason === "string" ? entry.reason : "";
  if (known !== undefined && reason !== "" && reason !== "needs a number min or max")
    return `${known}: ${reason}`;
  if (known !== undefined) return `${known}: range not read (it needs a number min or max)`;
  const words = key.slice(key.lastIndexOf(".") + 1).replace(/_/g, " ");
  return String(entry?.reason ?? "").startsWith("retired")
    ? `${words}: retired from the core metric set`
    : `${words}: figure not built yet`;
}

export function coreLinesView(
  answer: Partial<CoreLinesAnswer> | null | undefined,
  now: number = Date.now(),
  locale: "zh" | "en" = "en",
) {
  const zh = locale === "zh";
  const lines = Array.isArray(answer?.lines) ? answer.lines : [];
  const error =
    typeof answer?.ranges_error === "string" && answer.ranges_error !== ""
      ? answer.ranges_error
      : null;
  const ignored = Array.isArray(answer?.ignored_ranges) ? answer.ignored_ranges : [];
  const diagnostics = Array.isArray(answer?.diagnostics) ? answer.diagnostics : [];
  const alertFigures = Array.isArray(answer?.alert_figures) ? answer.alert_figures : [];
  const readingsOf = (l: Partial<CoreLine> | null | undefined) =>
    Array.isArray(l?.readings) ? l.readings : [];
  const names = new Map<string, string>();
  for (const f of [
    ...lines.flatMap((l) => [
      l?.north_star,
      ...(Array.isArray(l?.guardrails) ? l.guardrails : []),
      ...readingsOf(l),
    ]),
    ...alertFigures,
    ...diagnostics,
  ]) {
    if (typeof f?.key === "string" && typeof f?.name === "string") names.set(f.key, f.name);
  }
  const landedRows = diagnostics.find((f) => f?.key === "storage.landed_scratch_bytes")?.by_owner;
  const byMission = lines.find((l) => l?.line === "performance")?.north_star?.by_mission;
  const markL = (raw: unknown) => mark(raw, locale);
  return {
    rows: lines.map((l) => ({
      line: (zh ? LINE_NAMES_ZH[l?.line] : LINE_NAMES[l?.line]) ?? String(l?.line ?? ""),
      north_star: markL(l?.north_star),
      guardrails: Array.isArray(l?.guardrails) ? l.guardrails.map(markL) : [],
      readings: readingsOf(l).map(markL),
    })),
    notice:
      error === null
        ? null
        : zh
          ? `阈值文件不可读：${error}`
          : `ranges file unreadable: ${error}`,
    ignored: ignored.map((e) => `${e?.key}: ${e?.reason}`),
    pending: ignored.map((e) => pendingWords(e, names)),
    drills: (Array.isArray(answer?.drills) ? answer.drills : []).map((d) => drillMark(d, now)),
    scratch: (Array.isArray(answer?.scratch?.claimed) ? answer.scratch.claimed : []).map((c) =>
      scratchMark(c, now),
    ),
    landedScratch: Array.isArray(landedRows) ? landedRows.map(landedScratchMark) : [],
    byMission: Array.isArray(byMission) ? byMission.map(missionMark) : [],
    diagnostics: diagnostics.map(markL),
  };
}

export function trendView(figure: Partial<CoreFigure> | null | undefined, locale: "zh" | "en" = "en") {
  const points = (Array.isArray(figure?.trend) ? figure.trend : [])
    .map((p) => finite(p?.value))
    .filter((v): v is number => v !== null);
  if (points.length < 2 || points[0] === 0) return { points, change: null as string | null };
  const percent = ((points[points.length - 1] - points[0]) / Math.abs(points[0])) * 100;
  if (Math.abs(percent) < 0.5)
    return { points, change: (locale === "zh" ? "持平" : "steady") as string | null };
  return {
    points,
    change: `${
      locale === "zh" ? (percent > 0 ? "上升" : "下降") : percent > 0 ? "up" : "down"
    } ${Math.round(Math.abs(percent))}%` as string | null,
  };
}
