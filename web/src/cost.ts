import { peekApi, readApi } from "./api.ts";
import { compactCount } from "./format.ts";
import { tr, type Locale } from "./i18n.ts";
import { readNumber as finiteOr, readTrimmedText as optNonEmpty } from "./wire.ts";

export { compactCount };

export interface CostTokens {
  input: number;
  output: number;
  cache_write: number;
  cache_read: number;
}
export interface CostEntry {
  usd: number;
  tokens: CostTokens;
  unpriced_tokens: number;
}
export interface CostModel {
  model: string;
  usd: number | null;
  tokens: CostTokens;
  unpriced_tokens: number;
}
export interface CostLandings {
  landed: number;
  usd_per_landing: number | null;
}
export interface CostMission extends CostEntry, Partial<CostLandings> {
  mission: number;
  name?: string | null;
}
export interface CostTask extends CostEntry {
  task: number;
  mission: number | null;
  label: string | null;
}
export interface CostAgent extends CostEntry {
  agent: string;
}
export interface CostExecution extends CostEntry {
  execution: string;
  agent: string;
  task: number | null;
  requested_model?: string | null;
  reported_model?: string | null;
  attested_model?: string | null;
  model_mismatch?: boolean;
  usage_sources?: string[];
  models: CostModel[];
}

interface CostReconciliation {
  summary: {
    status: string;
    estimated_usd: number | null;
    actual_usd: number | null;
    delta_usd: number | null;
    unreconciled_reasons?: string[];
  };
  documents?: Array<{
    source: string;
    document_id: string;
    currency: string;
    period_start_ms: number;
    period_end_ms: number;
    ingested_at_ms: number;
    actual_amount: number;
    actual_usd: number | null;
    delta_usd: number | null;
    status: string;
  }>;
  total: number;
  truncated: boolean;
  executions?: Array<{
    execution: string;
    task_id: number | null;
    requested_model: string | null;
    reported_model: string | null;
    attested_model: string | null;
    model_mismatch?: boolean;
    usage_sources?: string[];
    missing_reason: string | null;
    estimated_usd: number | null;
    allocated_actual_usd: number | null;
    potential_duplicate_charge?: boolean;
    duplicate_charge_chain?: string[];
  }>;
}

export type NodeUsageStatus = "reported" | "stale" | "no_collector" | "unreachable";
export interface CostNodeUsage {
  total: CostEntry & { messages: number; deduped_tokens?: number };
  by_node: Array<{
    node: string;
    status: NodeUsageStatus;
    last_recorded_at_ms: number | null;
    messages: number;
    tokens: CostTokens;
    usd: number;
    deduped_tokens?: number;
    sources: string[];
  }>;
  by_model: Array<{
    model: string;
    source: string;
    tier?: ModelTier;
    messages: number;
    tokens: CostTokens;
    usd: number | null;
    unpriced_tokens: number;
  }>;
}

export interface CostBillingTiers {
  fixed_subscription: { tokens: CostTokens; messages: number; retail_equiv_usd: number };
  internal_free: { tokens: CostTokens; messages: number; usd: number };
  payg_api: { tokens: CostTokens; messages: number; estimated_usd: number };
  external_key: { tokens: CostTokens; messages: number; retail_equiv_usd: number };
  owner_cash_estimated_usd: number;
}

export interface CostAnswer extends CostLandings {
  window: string;
  mission?: number | null;
  since_ms: number;
  until_ms: number;
  total: CostEntry;
  models: CostModel[];
  missions: CostMission[];
  tasks: CostTask[];
  agents: CostAgent[];
  executions: CostExecution[];
  counted_since_ms: number | null;
  previous?: CostPrevious;
  trend?: CostStep[];
  trend_step_ms?: number;
  budgets?: CostBudget[];
  node_usage?: CostNodeUsage;
  billing_tiers?: CostBillingTiers;
  coverage?: CostCoverage;
  reconciliation?: CostReconciliation;
  roi_analysis?: CostRoiSnapshot | null;
}
export interface CostPrevious extends CostLandings {
  total: CostEntry;
  since_ms: number;
  until_ms: number;
}
export interface CostStep {
  since_ms: number;
  usd: number;
  unpriced_tokens: number;
}
export interface CostBudget {
  mission: number;
  budget_usd: number;
  spent_usd: number;
}

export type CoverageStatus =
  | "collected"
  | "collected_unpriced"
  | "not_provided"
  | "collection_failed";
export type CoverageReason = "unsupported" | "unknown" | "no_execution" | "failed";
export interface CostCoverageRow {
  execution: string;
  job: string;
  node: string | null;
  node_version: string | null;
  engine: string | null;
  requested_model: string | null;
  reported_models: string[];
  model_mismatch: boolean | null;
  task: number | null;
  mission: number | null;
  queued_at_ms: number;
  ended_at_ms: number;
  outcome: string;
  attempts: number;
  has_execution?: boolean;
  coverage: CoverageStatus;
  reason: CoverageReason | null;
  messages: number;
  tokens: CostTokens;
  unpriced_tokens: number;
  estimate_usd: number | null;
}
export interface CostCoverage {
  total: number;
  collected: number;
  collected_unpriced: number;
  not_provided: number;
  collection_failed: number;
  with_usage: number;
  missing: number;
  unpriced: number;
  model_mismatch: number;
  retried: number;
  reasons: Partial<Record<CoverageReason, number>>;
  outcomes: Record<string, number>;
  listed: number;
  truncated: boolean;
  executions: CostCoverageRow[];
}

export interface Row {
  key: string;
  usd: string;
  unpriced: boolean;
  unpriced_tokens: number;
  unpriced_text: string | null;
  unpriced_short: string | null;
  label: string | null;
  per_landing?: string;
  share: string | null;
  mission_id?: number | null;
}
export function rowLines(row: Row) {
  const second: string[] = [];
  if (row.unpriced_text) second.push(row.unpriced_text);
  if (row.per_landing !== undefined) second.push(row.per_landing);
  return { first: { key: row.key, label: row.label, usd: row.usd, share: row.share }, second };
}

const DOLLARS = new Intl.NumberFormat("en-US", {
  style: "currency",
  currency: "USD",
  minimumFractionDigits: 2,
  maximumFractionDigits: 2,
});
const TOKENS = new Intl.NumberFormat("en-US", { maximumFractionDigits: 0 });
const COUNT = new Intl.NumberFormat("en-US");

export function formatUsd(usd: number | null): string {
  if (usd === null || !Number.isFinite(usd)) return "—";
  if (usd === 0) return "$0.00";
  if (Math.abs(usd) < 0.005) return usd < 0 ? "-<$0.01" : "<$0.01";
  return DOLLARS.format(usd);
}

export const formatTokens = (tokens: number): string =>
  TOKENS.format(Number.isFinite(tokens) ? tokens : 0);

export const unpricedText = (tokens: number, locale: Locale = "en"): string | null =>
  !Number.isFinite(tokens) || tokens <= 0
    ? null
    : tr(
        locale,
        `+ ${formatTokens(tokens)} token 未定价`,
        `+ ${formatTokens(tokens)} token${tokens === 1 ? "" : "s"} unpriced`,
      );

export const unpricedShort = (tokens: number, locale: Locale = "en"): string | null =>
  !Number.isFinite(tokens) || tokens <= 0
    ? null
    : tr(locale, `+${compactCount(tokens)} 未定价`, `+${compactCount(tokens)} unpriced`);

export const unpricedWord = (locale: Locale = "en"): string => tr(locale, "未定价", "unpriced");

const count = (v: unknown): number => finiteOr(v, 0);
const tokenSum = (tokens: unknown): number => {
  if (typeof tokens !== "object" || tokens === null) return 0;
  const r = tokens as Record<string, unknown>;
  return count(r.input) + count(r.output) + count(r.cache_write) + count(r.cache_read);
};

function shown(entry: Partial<CostEntry> | null | undefined) {
  const usd = count(entry?.usd);
  const weight = count(entry?.unpriced_tokens);
  const priced = tokenSum(entry?.tokens) - weight;
  const unpriced = weight > 0;
  return {
    usd: unpriced && priced <= 0 && usd === 0 ? "unpriced" : formatUsd(usd),
    unpriced,
    order: usd,
    weight,
  };
}

export function perLanding(
  entry: Partial<CostLandings> | null | undefined,
  locale: Locale = "en",
): string {
  const landed = count(entry?.landed);
  if (landed <= 0) return tr(locale, "窗口内无落地", "no landing in the window");
  const usd =
    typeof entry?.usd_per_landing === "number" && Number.isFinite(entry.usd_per_landing)
      ? entry.usd_per_landing
      : null;
  return tr(
    locale,
    `每次落地 ${formatUsd(usd)}（落地 ${COUNT.format(landed)} 次）`,
    `${formatUsd(usd)} per landing (${COUNT.format(landed)} landed)`,
  );
}

export const TOP_ROWS = 10;

export function shareText(usd: number, windowUsd: number): string | null {
  if (!Number.isFinite(windowUsd) || windowUsd <= 0) return null;
  const pct = Number.isFinite(usd) ? (usd * 100) / windowUsd : 0;
  return pct > 0 && pct < 1 ? "<1%" : `${Math.round(pct) + 0}%`;
}

const NOUN_ZH: Record<string, string> = { task: "任务", agent: "Agent", mission: "任务组" };

export function fold(dollars: number[], noun: string, top = TOP_ROWS, locale: Locale = "en") {
  const rest = dollars.slice(top);
  if (!rest.length) return null;
  const sum = rest.reduce((all, usd) => all + (Number.isFinite(usd) ? usd : 0), 0);
  const usd = Math.round(sum * 100) / 100 + 0;
  return {
    count: rest.length,
    usd,
    text: tr(
      locale,
      `另 ${COUNT.format(rest.length)} 个${Object.hasOwn(NOUN_ZH, noun) ? NOUN_ZH[noun] : noun} · ${formatUsd(sum)}`,
      `${COUNT.format(rest.length)} more ${noun}${rest.length === 1 ? "" : "s"} · ${formatUsd(sum)}`,
    ),
  };
}
export type Fold = NonNullable<ReturnType<typeof fold>>;

export function costApiUrl(window: string, missionId: number | null = null): string {
  const params = new URLSearchParams({ window });
  if (missionId !== null && Number.isInteger(missionId) && missionId > 0)
    params.set("mission", String(missionId));
  return `/api/cost?${params.toString()}`;
}

const costAnswer = (raw: unknown) => raw as CostAnswer;
export const fetchCost = (window: string, missionId: number | null, signal: AbortSignal): Promise<CostAnswer> =>
  readApi(costApiUrl(window, missionId), signal, costAnswer);
export const peekCost = (window: string, missionId: number | null): CostAnswer | null =>
  peekApi(costApiUrl(window, missionId), costAnswer);

export function costRowHref(
  kind: "Missions" | "Tasks" | "Agents",
  row: Pick<Row, "key" | "mission_id">,
): string {
  if (kind === "Missions") {
    const m = /^#(\d+)$/.exec(row.key);
    return m ? `#/missions?mission=${m[1]}` : "#/missions";
  }
  if (kind === "Tasks") {
    const m = /^T(\d+)$/.exec(row.key);
    if (!m) return "#/missions";
    return row.mission_id != null && Number.isInteger(row.mission_id) && row.mission_id > 0
      ? `#/missions?mission=${row.mission_id}&task=${m[1]}`
      : `#/missions?task=${m[1]}`;
  }
  return `#/fleet/${encodeURIComponent(row.key)}`;
}

function rows<T>(
  entries: unknown,
  windowUsd: number,
  key: (e: T) => string,
  label: (e: T) => string | null = () => null,
  landings = false,
  locale: Locale = "en",
  missionId?: (e: T) => number | null,
): { rows: Row[]; dollars: number[] } {
  if (!Array.isArray(entries)) return { rows: [], dollars: [] };
  const sorted = (entries as T[])
    .map((e) => ({
      key: key(e),
      label: label(e),
      mission_id: missionId ? missionId(e) : undefined,
      per_landing: landings ? perLanding(e as Partial<CostLandings>, locale) : undefined,
      ...shown(e as Partial<CostEntry>),
    }))
    .sort((a, b) => b.order - a.order || b.weight - a.weight || a.key.localeCompare(b.key));
  return {
    rows: sorted.map(
      ({ key: id, label: named, mission_id, per_landing, usd, unpriced, weight, order }) => ({
        key: id,
        usd,
        unpriced,
        unpriced_tokens: weight,
        unpriced_text: unpricedText(weight, locale),
        unpriced_short: unpricedShort(weight, locale),
        label: named,
        share: shareText(order, windowUsd),
        ...(per_landing !== undefined ? { per_landing } : {}),
        ...(mission_id != null ? { mission_id } : {}),
      }),
    ),
    dollars: sorted.map((e) => e.order),
  };
}

export function unpricedNote(
  answer: Partial<CostAnswer> | null | undefined,
  say: (tokens: number) => string = formatTokens,
  locale: Locale = "en",
): string | null {
  const unpriced = count(answer?.total?.unpriced_tokens);
  if (unpriced <= 0) return null;
  const all = tokenSum(answer?.total?.tokens);
  const models = (Array.isArray(answer?.models) ? answer.models : [])
    .map((m) => {
      const g = (m as Partial<CostModel>).unpriced_tokens;
      const tokens = typeof g === "number" ? count(g) : m?.usd === null ? tokenSum(m?.tokens) : 0;
      return { name: String(m?.model ?? ""), tokens };
    })
    .filter((m) => m.tokens > 0 && m.name !== "")
    .sort((a, b) => b.tokens - a.tokens || a.name.localeCompare(b.name));
  const share = all > 0 ? unpriced / all : 0;
  const zh = locale === "zh";
  const pct = share >= 0.01 ? `${Math.round(share * 100)}%` : zh ? "不足 1%" : "under 1%";
  const named =
    models.length === 1
      ? zh
        ? `（${models[0].name}）`
        : ` (${models[0].name})`
      : models.length > 1
        ? zh
          ? `（${models.map((m) => `${m.name} ${say(m.tokens)}`).join("、")}）`
          : ` (${models.map((m) => `${m.name} ${say(m.tokens)}`).join(", ")})`
        : "";
  if (zh) {
    const of = all >= unpriced && all > 0 ? `（占 ${say(all)} 的 ${pct}）` : "";
    return `${say(unpriced)} 个 token${of}运行在未定价的模型上${named}：其费用未计入本页数字。可在 SPAWN_MODEL_PRICES 中为其定价（每百万 token 美元价：input、output、cache_write、cache_read）。`;
  }
  const of = all >= unpriced && all > 0 ? ` of ${say(all)} tokens (${pct})` : " tokens";
  const one = models.length === 1;
  return (
    `${say(unpriced)}${of} ran on ${one ? "a model" : "models"} with no price${named}: ` +
    `their cost is not in these figures. Price ${one ? "it" : "them"} in SPAWN_MODEL_PRICES ` +
    `(US dollars per million tokens: input, output, cache_write, cache_read).`
  );
}

export function countedSince(
  answer: Partial<CostAnswer> | null | undefined,
  locale: Locale = "en",
): string | null {
  const counted = answer?.counted_since_ms;
  const since = answer?.since_ms;
  if (
    typeof counted !== "number" ||
    !Number.isFinite(counted) ||
    typeof since !== "number" ||
    !Number.isFinite(since) ||
    since >= counted
  )
    return null;
  const minute = utcMinute(counted);
  return minute
    ? tr(locale, `自 ${minute} UTC 起计（此前无记录，数字可能偏低）`, `Counted since ${minute} UTC`)
    : null;
}

export function unpricedNoteTitle(
  view: Pick<CostView, "unpriced_note"> & { locale?: Locale },
): string {
  const hint = tr(
    view.locale ?? "en",
    "SPAWN_MODEL_PRICES 只覆盖同名内置价。用 spawn cost price set 登记的价格优先，自动补算未计价调用，保留已有费用。",
    "SPAWN_MODEL_PRICES is a JSON object overriding matching defaults. Prices from spawn cost price set take priority and fill missing costs without changing priced calls.",
  );
  return view.unpriced_note ? `${view.unpriced_note}\n\n${hint}` : hint;
}

export function costView(answer: Partial<CostAnswer> | null | undefined, locale: Locale = "en") {
  const total = shown(answer?.total);
  const windowUsd = total.order;
  const missions = rows<CostMission>(
    answer?.missions,
    windowUsd,
    (e) => `#${e.mission}`,
    (e) => optNonEmpty(e.name),
    true,
    locale,
  );
  const tasks = rows<CostTask>(
    answer?.tasks,
    windowUsd,
    (e) => `T${e.task}`,
    (e) => optNonEmpty(e.label),
    false,
    locale,
    (e) => (typeof e.mission === "number" && Number.isInteger(e.mission) ? e.mission : null),
  );
  const agents = rows<CostAgent>(
    answer?.agents,
    windowUsd,
    (e) => String(e.agent),
    () => null,
    false,
    locale,
  );
  return {
    locale,
    total: total.usd,
    unpriced: total.unpriced,
    unpriced_note: unpricedNote(answer, formatTokens, locale),
    unpriced_note_compact: unpricedNote(answer, compactCount, locale),
    per_landing: perLanding(answer, locale),
    missions: missions.rows,
    tasks: tasks.rows.slice(0, TOP_ROWS),
    tasks_more: fold(tasks.dollars, "task", TOP_ROWS, locale),
    agents: agents.rows.slice(0, TOP_ROWS),
    agents_more: fold(agents.dollars, "agent", TOP_ROWS, locale),
    since: countedSince(answer, locale),
  };
}
export type CostView = ReturnType<typeof costView>;

export const COVERAGE_ROWS_SHOWN = 50;

const COV_STATUS: Record<CoverageStatus, [string, string]> = {
  collected: ["已采集", "recorded"],
  collected_unpriced: ["已采集·未定价", "recorded, unpriced"],
  not_provided: ["未提供", "not provided"],
  collection_failed: ["采集失败", "collection failed"],
};
const COV_REASON_SHORT: Record<CoverageReason, [string, string]> = {
  unsupported: ["不支持", "unsupported"],
  unknown: ["原因未知", "reason unknown"],
  no_execution: ["无执行记录", "no execution record"],
  failed: ["运行失败", "run failed"],
};
const OUTCOME_TEXT: Record<string, [string, string]> = {
  completed: ["已完成", "completed"],
  failed: ["失败", "failed"],
  cancelled: ["已取消", "cancelled"],
  fallback_local: ["本地回退", "fell back locally"],
};

const outcomeWord = (o: string, locale: Locale): string =>
  OUTCOME_TEXT[o]?.[locale === "zh" ? 0 : 1] ?? o;

function coverageRowView(row: CostCoverageRow, locale: Locale) {
  const tokens = tokenSum(row.tokens);
  const unpriced = count(row.unpriced_tokens);
  const hasUsage = count(row.messages) > 0;
  const reported = Array.isArray(row.reported_models) ? row.reported_models : [];
  const li = locale === "zh" ? 0 : 1;
  return {
    key: String(row.job || row.execution || ""),
    execution: String(row.execution ?? ""),
    job: String(row.job ?? ""),
    node: row.node ?? null,
    nodeVersion: row.node_version ?? null,
    engine: row.engine ?? null,
    outcomeText: outcomeWord(String(row.outcome ?? ""), locale),
    status: row.coverage,
    statusText: COV_STATUS[row.coverage][li],
    reasonText: row.reason
      ? row.reason === "unsupported"
        ? tr(locale, "不支持（无法读取原生用量）", "unsupported (no native usage to read)")
        : COV_REASON_SHORT[row.reason][li]
      : null,
    mismatchText:
      row.model_mismatch === true
        ? tr(
            locale,
            `模型标识不符：请求 ${row.requested_model ?? "?"}，上报 ${reported.join("、")}`,
            `model mismatch: requested ${row.requested_model ?? "?"}, reported ${reported.join(", ")}`,
          )
        : null,
    attempts: count(row.attempts),
    usageText: hasUsage ? compactCount(tokens) : "—",
    estimateText: !hasUsage
      ? "—"
      : unpriced > 0 && tokens - unpriced <= 0
        ? unpricedWord(locale)
        : formatUsd(typeof row.estimate_usd === "number" ? row.estimate_usd : null),
    paidText: tr(locale, "未知（无回执）", "unknown (no receipt)"),
    unpricedText: unpricedText(unpriced, locale),
  };
}

export function coverageView(
  answer: Partial<CostAnswer> | null | undefined,
  locale: Locale = "en",
) {
  const cov = answer?.coverage;
  const total = count(cov?.total);
  const withUsage = count(cov?.with_usage);
  const missing = count(cov?.missing);
  const share = total > 0 ? withUsage / total : 0;
  const pct =
    total <= 0 ? "0%" : withUsage > 0 && share < 0.01 ? "<1%" : `${Math.round(share * 100)}%`;
  const reasons = cov?.reasons ?? {};
  const li = locale === "zh" ? 0 : 1;
  const reasonBits = (Object.keys(COV_REASON_SHORT) as CoverageReason[])
    .filter((r) => count(reasons[r]) > 0)
    .map((r) => `${count(reasons[r])} ${COV_REASON_SHORT[r][li]}`);
  const outcomes = cov?.outcomes ?? {};
  const optCount = (n: unknown, zh: string, en: string) =>
    count(n) > 0 ? [`${count(n)} ${tr(locale, zh, en)}`] : [];
  const outcomeBits = [
    ...(["completed", "failed", "cancelled"] as const).map(
      (k) => `${count(outcomes[k])} ${outcomeWord(k, locale)}`,
    ),
    ...(count(outcomes.fallback_local) > 0
      ? [`${count(outcomes.fallback_local)} ${outcomeWord("fallback_local", locale)}`]
      : []),
    ...optCount(cov?.retried, "重试", "retried"),
    ...optCount(cov?.model_mismatch, "模型标识不符", "model mismatches"),
  ];
  const all = Array.isArray(cov?.executions) ? cov.executions : [];
  const covRows = all.slice(0, COVERAGE_ROWS_SHOWN).map((r) => coverageRowView(r, locale));
  return {
    total,
    withUsage,
    missing,
    headline: tr(
      locale,
      `共 ${total} 次执行，${withUsage} 次有用量（${pct}）`,
      `${withUsage} of ${total} executions have usage (${pct})`,
    ),
    detail: tr(
      locale,
      `缺失 ${missing}：${reasonBits.length ? reasonBits.join("、") : "—"}`,
      `${missing} missing: ${reasonBits.length ? reasonBits.join(", ") : "—"}`,
    ),
    outcomes: outcomeBits.join(" · "),
    columns: {
      status: tr(locale, "覆盖", "Coverage"),
      usage: tr(locale, "订阅内用量", "In-plan usage"),
      estimate: tr(locale, "价表估算", "Price-table estimate"),
      paid: tr(locale, "实付", "Actual paid"),
    },
    paidNote: tr(
      locale,
      "实付未读取供应商回执，金额未知，不能按零计。",
      "Actual paid is unknown: no provider receipt is read, never zero.",
    ),
    rows: covRows,
    shown: covRows.length,
    truncated: cov?.truncated === true || all.length > covRows.length,
  };
}

export type CoverageRowView = ReturnType<typeof coverageRowView>;
export type CoverageView = ReturnType<typeof coverageView>;
export const TOP_BARS = 5;
const HOUR_MS = 3_600_000;

function lengthWords(
  answer: Partial<CostAnswer> | null | undefined,
  locale: Locale = "en",
): string {
  const len = finiteOr(answer?.until_ms, 0) - finiteOr(answer?.since_ms, 0);
  if (len > 0 && len <= 86_400_000)
    return tr(locale, `${Math.round(len / HOUR_MS)} 小时`, `${Math.round(len / HOUR_MS)} h`);
  if (len > 86_400_000)
    return tr(locale, `${Math.round(len / 86_400_000)} 天`, `${Math.round(len / 86_400_000)} days`);
  return String(answer?.window ?? tr(locale, "窗口", "window"));
}

export function spendDelta(
  answer: Partial<CostAnswer> | null | undefined,
  locale: Locale = "en",
): string | null {
  const prev = answer?.previous;
  if (!prev || typeof prev !== "object") return null;
  const now = finiteOr(answer?.total?.usd, 0);
  const before = finiteOr(prev.total?.usd, 0);
  const len = lengthWords(answer, locale);
  if (before <= 0) {
    const was = shown(prev.total).usd;
    const fig = was === "unpriced" ? unpricedWord(locale) : was;
    return tr(locale, `前 ${len}：${fig}`, `previous ${len}: ${fig}`);
  }
  const pct = Math.round(((now - before) * 100) / before);
  if (pct === 0) return tr(locale, `与前 ${len} 持平`, `same as previous ${len}`);
  const arrow = pct > 0 ? "▲" : "▼";
  return tr(
    locale,
    `${arrow} ${Math.abs(pct)}% 较前 ${len}`,
    `${arrow} ${Math.abs(pct)}% vs previous ${len}`,
  );
}

const tokenParts = (entry: Partial<CostEntry> | null | undefined) => {
  const t = (entry?.tokens ?? {}) as Partial<CostTokens>;
  return { input: count(t.input), cache_read: count(t.cache_read), all: tokenSum(entry?.tokens) };
};

export function cacheShare(entry: Partial<CostEntry> | null | undefined): string {
  const { input, cache_read } = tokenParts(entry);
  const read = cache_read + input;
  if (read <= 0) return "—";
  if (cache_read < read && (cache_read * 100) / read >= 99.5) return ">99%";
  return shareText(cache_read, read) ?? "—";
}

const utcMinute = (ms: number): string => {
  const at = new Date(ms);
  return Number.isNaN(at.getTime()) ? "" : at.toISOString().slice(0, 16).replace("T", " ");
};

export function trendBars(answer: Partial<CostAnswer> | null | undefined, locale: Locale = "en") {
  const steps = Array.isArray(answer?.trend) ? answer.trend : [];
  const step = finiteOr(answer?.trend_step_ms, HOUR_MS);
  const until = finiteOr(answer?.until_ms, Infinity);
  const top = steps.reduce((m, s) => Math.max(m, finiteOr(s?.usd, 0)), 0);
  return steps.map((s) => {
    const usd = finiteOr(s?.usd, 0);
    const unpricedTokens = count(s?.unpriced_tokens);
    const since = finiteOr(s?.since_ms, 0);
    const extra = unpricedText(unpricedTokens, locale);
    const start = utcMinute(since);
    return {
      label: start ? (step <= HOUR_MS ? start.slice(11) : start.slice(5, 10)) : "",
      title: `${start} – ${utcMinute(Math.min(since + step, until))} UTC: ${formatUsd(usd)}${extra ? ` ${extra}` : ""}`,
      height: top > 0 && usd > 0 ? Math.max(2, Math.round((usd * 100) / top)) : 0,
      unpriced: unpricedTokens > 0,
    };
  });
}

export function budgetGauges(
  answer: Partial<CostAnswer> | null | undefined,
  locale: Locale = "en",
) {
  const names = new Map<number, string | null>(
    (Array.isArray(answer?.missions) ? answer.missions : []).map((m) => [
      m.mission,
      optNonEmpty(m.name),
    ]),
  );
  return (Array.isArray(answer?.budgets) ? answer.budgets : [])
    .filter((b) => finiteOr(b?.budget_usd, 0) > 0)
    .map((b) => {
      const budget = finiteOr(b.budget_usd, 0);
      const spent = finiteOr(b.spent_usd, 0);
      const ratio = spent / budget;
      return {
        key: `#${b.mission}`,
        label: names.get(b.mission) ?? null,
        text: tr(
          locale,
          `今日已用 ${formatUsd(spent)} / ${formatUsd(budget)}（UTC）`,
          `${formatUsd(spent)} of ${formatUsd(budget)} today (UTC)`,
        ),
        percent: ratio > 0 && ratio < 0.01 ? "<1%" : `${Math.round(ratio * 100)}%`,
        width: Math.min(100, Math.max(0, ratio * 100)),
        over: spent >= budget,
      };
    });
}

function mergeFleetModels(
  remote: CostModel[] | undefined,
  nodeModels: CostNodeUsage["by_model"],
): CostModel[] {
  const byKey = new Map<string, CostModel>();
  const add = (model: string, usd: number | null, tokens: CostTokens, unpricedTokens: number) => {
    const key = model.toLowerCase();
    const cur = byKey.get(key);
    if (!cur) {
      byKey.set(key, {
        model,
        usd: typeof usd === "number" && Number.isFinite(usd) ? usd : null,
        tokens: {
          input: count(tokens.input),
          output: count(tokens.output),
          cache_write: count(tokens.cache_write),
          cache_read: count(tokens.cache_read),
        },
        unpriced_tokens: count(unpricedTokens),
      });
      return;
    }
    if (typeof usd === "number" && Number.isFinite(usd)) {
      cur.usd = (cur.usd ?? 0) + usd;
    }
    cur.tokens.input += count(tokens.input);
    cur.tokens.output += count(tokens.output);
    cur.tokens.cache_write += count(tokens.cache_write);
    cur.tokens.cache_read += count(tokens.cache_read);
    cur.unpriced_tokens += count(unpricedTokens);
  };
  for (const m of remote ?? []) add(String(m.model), m.usd, m.tokens, m.unpriced_tokens);
  for (const m of nodeModels) {
    if (m.tier === "external_key") continue;
    add(String(m.model), m.usd, m.tokens, m.unpriced_tokens);
  }
  return [...byKey.values()];
}

export function dashboard(answer: Partial<CostAnswer> | null | undefined, locale: Locale = "en") {
  const fleet = answer?.mission == null && answer?.node_usage != null;
  const remoteTotal = answer?.total;
  const nodeTotal = answer?.node_usage?.total;
  const entry: Partial<CostEntry> | undefined = fleet && nodeTotal
    ? {
        usd: count(remoteTotal?.usd) + count(nodeTotal.usd),
        tokens: {
          input: count(remoteTotal?.tokens?.input) + count(nodeTotal.tokens?.input),
          output: count(remoteTotal?.tokens?.output) + count(nodeTotal.tokens?.output),
          cache_write: count(remoteTotal?.tokens?.cache_write) + count(nodeTotal.tokens?.cache_write),
          cache_read: count(remoteTotal?.tokens?.cache_read) + count(nodeTotal.tokens?.cache_read),
        },
        unpriced_tokens: count(remoteTotal?.unpriced_tokens) + count(nodeTotal.unpriced_tokens),
      }
    : remoteTotal;
  const total = shown(entry);
  const windowUsd = total.order;
  const { all, input, cache_read } = tokenParts(entry);
  const unpricedTokens = count(entry?.unpriced_tokens);
  const landed = count(answer?.landed);
  const sourceModels = fleet && answer?.node_usage
    ? mergeFleetModels(answer?.models, answer.node_usage.by_model)
    : answer?.models;
  const models = rows<CostModel>(
    sourceModels,
    windowUsd,
    (e) => String(e.model),
    () => null,
    false,
    locale,
  );
  const trend = trendBars(answer, locale);
  const trendTopUsd = (Array.isArray(answer?.trend) ? answer.trend : []).reduce(
    (m, s) => Math.max(m, finiteOr(s?.usd, 0)),
    0,
  );
  const step = finiteOr(answer?.trend_step_ms, HOUR_MS);
  const tiers = fleet ? answer?.billing_tiers : undefined;
  return {
    spend: {
      value: total.usd === "unpriced" ? unpricedWord(locale) : total.usd,
      detail: tiers
        ? tr(
            locale,
            `按量现金 ${formatUsd(tiers.owner_cash_estimated_usd)} · 订阅等值 ${formatUsd(tiers.fixed_subscription.retail_equiv_usd)}`,
            `cash ${formatUsd(tiers.owner_cash_estimated_usd)} · sub equiv ${formatUsd(tiers.fixed_subscription.retail_equiv_usd)}`,
          )
        : (spendDelta(answer, locale) ??
          tr(locale, `近 ${lengthWords(answer, locale)}`, `last ${lengthWords(answer)}`)),
      title: fleet
        ? tr(
            locale,
            "全网远程执行与节点本机采集的合并已定价美元（含按量现金与订阅零售等值）",
            "Combined priced dollars across remote executions and fleet node ingest (PAYG cash plus subscription retail equiv)",
          )
        : tr(
            locale,
            "本窗口已定价的美元支出，与紧邻其前、等长的上一窗口相比",
            "The window's priced dollars, against the window of equal length just before it",
          ),
    },
    tokens: {
      value: compactCount(all),
      detail: tr(
        locale,
        `已定价 ${compactCount(Math.max(0, all - unpricedTokens))}`,
        `${compactCount(Math.max(0, all - unpricedTokens))} priced`,
      ),
      title: tr(
        locale,
        `${formatTokens(all)} token：input、output、cache write 与 cache read`,
        `${formatTokens(all)} tokens: input, output, cache write and cache read`,
      ),
    },
    cache: {
      value: cacheShare(entry),
      detail: tr(
        locale,
        `${compactCount(cache_read + input)} 中 ${compactCount(cache_read)} 命中缓存`,
        `${compactCount(cache_read)} of ${compactCount(cache_read + input)} read from cache`,
      ),
      title: tr(
        locale,
        "cache read token ÷（cache read + input token）",
        "Cache-read tokens over cache-read plus input tokens",
      ),
    },
    landing: {
      value: landed > 0 ? formatUsd(finiteOr(answer?.usd_per_landing, Number.NaN)) : "—",
      detail:
        landed > 0
          ? tr(locale, `落地 ${COUNT.format(landed)} 次`, `${COUNT.format(landed)} landed`)
          : tr(locale, "窗口内无落地", "no landing in the window"),
      title: tr(
        locale,
        "本窗口已定价美元 ÷ 窗口内落地或被验收的任务数",
        "The window's priced dollars over the tasks that landed or were accepted in it",
      ),
    },
    trend,
    trend_peak_label: trendTopUsd > 0 ? formatUsd(trendTopUsd) : null,
    trend_note:
      step <= HOUR_MS
        ? tr(locale, "按小时从现在回溯，UTC", "hours back from now, UTC")
        : tr(locale, "按天从现在回溯，UTC", "days back from now, UTC"),
    trend_unpriced: trend.filter((b) => b.unpriced).length,
    budgets: budgetGauges(answer, locale),
    models: models.rows.slice(0, TOP_BARS).map((row, idx) => ({
      ...row,
      share: row.usd === "unpriced" ? null : row.share,
      width:
        windowUsd > 0
          ? Math.min(100, Math.max(0, (finiteOr(models.dollars[idx], 0) * 100) / windowUsd))
          : 0,
    })),
  };
}

export type TrendBar = ReturnType<typeof trendBars>[number];
export type BudgetGauge = ReturnType<typeof budgetGauges>[number];
export type Dashboard = ReturnType<typeof dashboard>;
export type RankBar = Dashboard["models"][number];

const REC_STATUS: Record<string, [string, string]> = {
  reconciled: ["已对账", "Reconciled"],
  unreconciled_no_bill: ["未对账（无账单）", "Unreconciled (no bill)"],
  unreconciled_missing_fx: ["未对账（缺汇率）", "Unreconciled (missing FX)"],
  unreconciled_unpriced: ["未对账（用量未定价）", "Unreconciled (unpriced)"],
};
const recStatus = (s: string, locale: Locale) =>
  (Object.hasOwn(REC_STATUS, s) ? REC_STATUS[s] : ["未对账", "Unreconciled"])[locale === "zh" ? 0 : 1];
const fmtOptUsd = (v: number | null | undefined) => formatUsd(v ?? null);
const fmtSignedUsd = (v: number | null | undefined) =>
  typeof v !== "number" || !Number.isFinite(v)
    ? "—"
    : v === 0
      ? "$0.00"
      : `${v > 0 ? "+" : "-"}${formatUsd(Math.abs(v))}`;
const fmtIsoDay = (ms: number) => (Number.isFinite(ms) ? `${utcMinute(ms)}Z` : "—");

export function reconciliationView(
  answer: Partial<CostAnswer> | null | undefined,
  locale: Locale = "en",
) {
  const rec = answer?.reconciliation;
  if (!rec) return null;
  const reasons = rec.summary.unreconciled_reasons ?? [];
  const shownExecs = (rec.executions ?? []).slice(0, 25);
  const total = count(rec.total);
  return {
    status_label: recStatus(rec.summary.status, locale),
    reconciled: rec.summary.status === "reconciled",
    estimated: fmtOptUsd(rec.summary.estimated_usd),
    actual: fmtOptUsd(rec.summary.actual_usd),
    delta: fmtSignedUsd(rec.summary.delta_usd),
    unreconciled_note: reasons.length ? reasons.join(", ") : null,
    documents: (rec.documents ?? []).map((d) => ({
      key: `${d.source}:${d.document_id}`,
      source: d.source,
      document_id: d.document_id,
      actual_amount: `${d.actual_amount} ${d.currency}`,
      actual_usd: fmtOptUsd(d.actual_usd),
      delta_usd: fmtSignedUsd(d.delta_usd),
      period_label: `${fmtIsoDay(d.period_start_ms)} → ${fmtIsoDay(d.period_end_ms)}`,
      ingested_label: fmtIsoDay(d.ingested_at_ms),
      status_label: recStatus(d.status, locale),
    })),
    executions: shownExecs.map((r) => ({
      execution: r.execution,
      task_id: r.task_id,
      requested_model: r.requested_model ?? "—",
      reported_model: r.reported_model ?? "—",
      attested_model: r.attested_model ?? "—",
      model_mismatch: Boolean(r.model_mismatch),
      usage_sources: (r.usage_sources ?? []).join(", ") || "—",
      missing_reason: r.missing_reason,
      estimated_usd: fmtOptUsd(r.estimated_usd),
      allocated_actual_usd: fmtOptUsd(r.allocated_actual_usd),
      potential_duplicate_charge: Boolean(r.potential_duplicate_charge),
      duplicate_charge_title:
        r.potential_duplicate_charge && r.duplicate_charge_chain?.length
          ? r.duplicate_charge_chain.join(" → ")
          : undefined,
    })),
    truncated_note:
      rec.truncated || total > shownExecs.length
        ? tr(
            locale,
            `仅展示前 ${shownExecs.length} 条，共 ${COUNT.format(total)} 次执行`,
            `Showing ${shownExecs.length} of ${COUNT.format(total)} executions`,
          )
        : null,
  };
}
export type ReconciliationView = NonNullable<ReturnType<typeof reconciliationView>>;

const sumTok = (t: CostTokens) =>
  finiteOr(t.input, 0) + finiteOr(t.output, 0) + finiteOr(t.cache_write, 0) + finiteOr(t.cache_read, 0);

export function nodeUsageStatusLabel(status: NodeUsageStatus, locale: Locale): string {
  switch (status) {
    case "reported":
      return tr(locale, "已上报", "Reported");
    case "stale":
      return tr(locale, "过期", "Stale");
    case "no_collector":
      return tr(locale, "未开启采集", "No collector");
    case "unreachable":
      return tr(locale, "不可达", "Unreachable");
  }
}

export type ModelTier = "payg_api" | "fixed_subscription" | "internal_free" | "external_key";

export function billingTierBadgeLabel(tier: ModelTier, locale: Locale): string {
  switch (tier) {
    case "payg_api":
      return tr(locale, "按量", "PAYG");
    case "fixed_subscription":
      return tr(locale, "订阅", "Sub");
    case "internal_free":
      return tr(locale, "免费", "Free");
    case "external_key":
      return tr(locale, "外部 Key", "Ext");
  }
}

export function sortNodeUsageModels(rows: CostNodeUsage["by_model"]): CostNodeUsage["by_model"] {
  return [...rows].sort((a, b) => {
    const au = a.usd === null ? -Infinity : a.usd;
    const bu = b.usd === null ? -Infinity : b.usd;
    if (au !== bu) return bu - au;
    const at = sumTok(a.tokens);
    const bt = sumTok(b.tokens);
    if (at !== bt) return bt - at;
    const mc = a.model.localeCompare(b.model);
    return mc !== 0 ? mc : a.source.localeCompare(b.source);
  });
}

export function billingTiersSummary(tiers: CostBillingTiers, locale: Locale) {
  return [
    {
      id: "payg_api",
      label: tr(locale, "按量 API 现金估算", "PAYG API cash estimate"),
      amount: formatUsd(tiers.payg_api.estimated_usd),
      tokens: formatTokens(sumTok(tiers.payg_api.tokens)),
      note: tr(locale, "计入现金支出", "Included in cash total"),
      tone: "text-foreground",
    },
    {
      id: "fixed_subscription",
      label: tr(locale, "固定订阅（零售等值）", "Subscription (retail equiv)"),
      amount: formatUsd(tiers.fixed_subscription.retail_equiv_usd),
      tokens: formatTokens(sumTok(tiers.fixed_subscription.tokens)),
      note: tr(locale, "非现金支出，不计入 API 账单", "Non-cash equivalent"),
      tone: "text-muted-foreground",
    },
    {
      id: "internal_free",
      label: tr(locale, "内部免费通道", "Internal free"),
      amount: "$0.00",
      tokens: formatTokens(sumTok(tiers.internal_free.tokens)),
      note: tr(locale, "公司/内部配额", "Internal quota"),
      tone: "text-success",
    },
    {
      id: "external_key",
      label: tr(locale, "外部 Key（隔离）", "External key (isolated)"),
      amount: formatUsd(tiers.external_key.retail_equiv_usd),
      tokens: formatTokens(sumTok(tiers.external_key.tokens)),
      note: tr(locale, "不计入 Owner 总额", "Excluded from owner total"),
      tone: "text-muted-foreground",
    },
  ] as const;
}

export type CostTab = "overview" | "roi";
export type RoiHealth =
  | { kind: "Healthy" }
  | { kind: "Watch"; alerts: number }
  | { kind: "Alert"; alerts: number };
export type RoiTier = { kind: "High" } | { kind: "Medium" } | { kind: "Low" } | { kind: "Overhead" };
export type ModelCostTier =
  | { kind: "Free" } | { kind: "CheapPlan" } | { kind: "ScarceQuota" } | { kind: "HighMult" } | { kind: "Retired" };

export interface RoiCaseRef {
  title: string; model: string; tokens: number; calls: number; role_tag: string; detail: string;
}

export interface RoiHistoryPoint {
  day: string; matched_tokens: number; free_pct: number; gpt62_raw_tokens: number;
  gpt62_misuse_pct: number; marathons: number; tool_bloat: number; merged_prs: number;
}

export interface RoiWindowReport {
  health: RoiHealth;
  summary: string;
  matched_tokens: number;
  threads_analyzed: number;
  match_rate_pct: number;
  total_merged_prs: number;
  free_cheap_tokens: number;
  scarce_tokens: number;
  ark_weighted_tokens: number;
  models: Array<{
    model: string; channel: string; tier: ModelCostTier; multiplier_x10: number;
    threads: number; calls: number; total_tokens: number; ark_weighted_tokens: number;
    share_pct: number; ark_share_pct: number; top_directions: string; top_cases: RoiCaseRef[];
  }>;
  directions: Array<{
    id: string; label: string; threads: number; total_tokens: number;
    free_cheap_tokens: number; scarce_tokens: number; ark_weighted_tokens: number;
    merged_prs: number; tokens_per_pr: number; roi_tier: RoiTier;
    model_mix: string; top_cases: RoiCaseRef[];
  }>;
  archetypes: Array<{
    code: string; label: string; threads: number;
    free_cheap_tokens: number; scarce_tokens: number; ark_weighted_tokens: number; top_case: string;
  }>;
  marathons: Array<{
    title: string; direction: string; model: string; total_tokens: number; calls: number;
    avg_ctx_k: number; pct_over_200k: number; human_msgs: number; wake_msgs: number; node: string;
  }>;
  gpt62: {
    total_threads: number; total_raw_tokens: number; total_ark_weighted: number;
    micro_review_pct: number; hard_p0_pct: number; routine_misuse_pct: number; cases: RoiCaseRef[];
  };
  model_bench: Array<{
    repo: string; task_kind: string; model: string; samples: number;
    median_tokens: number; median_calls: number; median_ark_weighted: number; pass_pct: number;
  }>;
  tool_bloat: Array<{
    title: string; direction: string; model: string; total_tokens: number; calls: number;
    read_cmds: number; dup_cmds: number; stdout_kb: number; pattern: string;
  }>;
  actions: string[];
}

export interface CostRoiSnapshot {
  generated_at_ms: number;
  analyzer_version: string;
  sources: string[];
  health: RoiHealth;
  summary: string;
  daily_trend: RoiHistoryPoint[];
  window_7d: RoiWindowReport;
  window_24h: RoiWindowReport;
}

export function costTabFromHash(hash: string): CostTab {
  const q = hash.indexOf("?");
  if (q < 0) return "overview";
  return new URLSearchParams(hash.slice(q + 1)).get("tab") === "roi" ? "roi" : "overview";
}

export function costRoiWindow(
  snap: CostRoiSnapshot | null | undefined,
  windowId: string,
): RoiWindowReport | null {
  if (!snap) return null;
  return windowId === "24h" ? snap.window_24h : snap.window_7d;
}
