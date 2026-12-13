// The cost page's figures (objective 041), from what `GET /api/cost?window=`
// answers (crates/spawn-cli/src/cost.rs): the total, and each mission, task
// and agent, in dollars, most costly first. Pure, importing only format.ts
// and i18n.ts (both free of React and the DOM at import), so node loads it
// alone (type stripping, no bundler): the page's fetch lives in
// components/cost/CostView.tsx. Every function that writes words takes the
// page's locale last, English by default (the scenarios and crate tests
// read the English words).
//
// The scorecard's rule holds here too (GitHub #16 item 3): a cost that is
// not zero never reads as zero. Use on a model no price names is "unpriced",
// never "$0.00": it cost something no price says.

import { compactCount } from "./format.ts";
import { tr } from "./i18n.ts";
import type { Locale } from "./i18n.ts";

export { compactCount };

/** Token counts of one entry: every message, priced or not. */
export interface CostTokens {
  input: number;
  output: number;
  cache_write: number;
  cache_read: number;
}

/** What one mission, task, agent or the whole window cost. */
export interface CostEntry {
  usd: number;
  tokens: CostTokens;
  /** The four counts of the messages under a model with no price. */
  unpriced_tokens: number;
}

export interface CostModel {
  model: string;
  /** Null: the model has no price. */
  usd: number | null;
  tokens: CostTokens;
  /** Its four counts when the model has no price, 0 when it has one. */
  unpriced_tokens: number;
}

/** What a landing cost (objective 060): the tasks that landed or were
 * accepted in the window, as the scorecard counts landings, and the priced
 * dollars over them (null when none landed). */
export interface CostLandings {
  landed: number;
  usd_per_landing: number | null;
}

export interface CostMission extends CostEntry, Partial<CostLandings> {
  mission: number;
  /** The mission's name, as `/api/missions` gives its `mission_name`;
   * null for a mission the record does not hold. */
  name?: string | null;
}

export interface CostTask extends CostEntry {
  task: number;
  mission: number | null;
  /** The task's label, as `/api/missions` gives it; null for a task the
   * record does not hold. */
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
  watermark: { event_id: number; as_of_ms: number };
  allocation_basis: string;
  summary: {
    status: string;
    estimated_usd: number | null;
    actual_usd: number | null;
    delta_usd: number | null;
    delta_pct: number | null;
    unreconciled_reasons: string[];
    bill_documents: number;
    model_mismatches: number;
    attested_executions: number;
    potential_duplicate_charges: number;
  };
  documents: Array<{
    source: string;
    document_id: string;
    currency: string;
    period_start_ms: number;
    period_end_ms: number;
    ingested_at_ms: number;
    lines: number;
    actual_amount: number;
    actual_usd: number | null;
    estimated_usd: number | null;
    delta_usd: number | null;
    status: string;
    unreconciled_reason: string | null;
  }>;
  total: number;
  listed: number;
  truncated: boolean;
  executions: Array<{
    execution: string;
    task_id: number | null;
    mission_id: number | null;
    agent: string | null;
    attempts: number;
    outcome: string;
    requested_model: string | null;
    reported_model: string | null;
    reported_models: string[];
    attested_model: string | null;
    attestation_kind: string | null;
    attestation_ref: string | null;
    model_mismatch: boolean;
    grading_excluded: boolean;
    usage_sources: string[];
    usage_status: string;
    missing_reason: string | null;
    estimated_usd: number | null;
    tokens: CostTokens;
    unpriced_tokens: number;
    allocated_actual_usd: number | null;
    delta_usd: number | null;
    reconciliation_status: string;
    potential_duplicate_charge: boolean;
    duplicate_charge_reason: string | null;
    duplicate_charge_chain: string[];
  }>;
}

/** `GET /api/cost?window=24h|7d[&mission=<id>]`. */
export interface CostAnswer extends CostLandings {
  window: string;
  /** Present when `/api/cost` was filtered with `?mission=<id>`. */
  mission?: number | null;
  since_ms: number;
  until_ms: number;
  total: CostEntry;
  models: CostModel[];
  missions: CostMission[];
  tasks: CostTask[];
  agents: CostAgent[];
  executions: CostExecution[];
  /** The time of the earliest message the cost record holds; null when it
   * holds none (objective 048). */
  counted_since_ms: number | null;
  /** The window of equal length just before this one (GitHub #64); absent
   * in an answer from before it. */
  previous?: CostPrevious;
  /** The window in steps of `trend_step_ms`, oldest first. */
  trend?: CostStep[];
  trend_step_ms?: number;
  /** Each mission with a daily budget and its spend of the UTC day so far:
   * the reading the `cost_budget` alert takes. */
  budgets?: CostBudget[];
  /** Per-execution usage coverage of the window's remote agent jobs
   * (GitHub #728); absent in an answer from before it. */
  coverage?: CostCoverage;
  /** Derived model-attestation, bill-reconciliation, reversible allocation,
   * and attempt-chain duplicate-charge audit (GitHub #733). */
  reconciliation?: CostReconciliation;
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

/** One remote agent job's usage coverage (GitHub #728): whether its
 * execution has usage, and when it does whether every message is priced.
 * The denominator is every agent job that finished in the window, so a job
 * with no usage and no execution record is still a row. */
export type CoverageStatus =
  | "collected"
  | "collected_unpriced"
  | "not_provided"
  | "collection_failed";

/** Why a job has no usage. `unsupported`: the source could not read a
 * native session; `unknown`: it could, and the run ended, yet sent none;
 * `no_execution`: the terminal pushed nothing; `failed`: the run failed. */
export type CoverageReason = "unsupported" | "unknown" | "no_execution" | "failed";

export interface CostCoverageRow {
  /** `exec_<job_id>` (AR-5C); the execution the cost record keys. */
  execution: string;
  job: string;
  node: string | null;
  node_version: string | null;
  engine: string | null;
  /** The grant's `inputs.model`; null when it pinned none. */
  requested_model: string | null;
  /** The model(s) the usage named. */
  reported_models: string[];
  /** True when a reported model differs from the requested one; null when
   * no model was requested. */
  model_mismatch: boolean | null;
  task: number | null;
  mission: number | null;
  /** When the job was enqueued (a remote execution records no start event). */
  queued_at_ms: number;
  ended_at_ms: number;
  outcome: string;
  attempts: number;
  /** Whether any event or cost message named the execution; false for a job
   * whose terminal pushed nothing (still in the denominator). */
  has_execution?: boolean;
  coverage: CoverageStatus;
  reason: CoverageReason | null;
  messages: number;
  tokens: CostTokens;
  unpriced_tokens: number;
  /** The priced messages' dollars; null when there are no messages. */
  estimate_usd: number | null;
}

/** The window's coverage of its remote agent jobs (GitHub #728): the
 * denominator and the four outcomes, the missing reasons, and each job's
 * row (the API lists at most 500, `truncated` past that). */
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

/** One line of the page: its id, its cost as shown, whether any of its use
 * was on a model with no price and how many tokens that was, and (a task's)
 * the label the API gives it. */
export interface Row {
  key: string;
  usd: string;
  unpriced: boolean;
  /** Tokens of its use on models with no price; 0 when none. */
  unpriced_tokens: number;
  /** "+ 220,000 tokens unpriced"; null when none. */
  unpriced_text: string | null;
  /** The same count made compact, for the badge: "+485M unpriced"
   * ([`unpricedShort`]); null when none. */
  unpriced_short: string | null;
  /** A task's label or a mission's name as the API gives it; null
   * otherwise. */
  label: string | null;
  /** A mission's own dollars per landing ([`perLanding`]); absent on a
   * task's or an agent's line. */
  per_landing?: string;
  /** Its dollars over the window's, a whole percent rounded to the nearest
   * ("14%"); "<1%" when above zero and under one percent; null when the
   * window cost nothing priced ([`shareText`]). */
  share: string | null;
  /** Parent mission id for task rows when known, so deep links keep project context. */
  mission_id?: number | null;
}

/** A row as the page lays it out (objective 079): `first` is one line, its
 * key, label, amount and share, the amount and share always in full and
 * the label truncating before them; `second` is the line under it, in
 * full and wrapping if it must: its unpriced mark's text, then its
 * per-landing text, each only when the row has it ([] for neither). */
export interface RowLines {
  first: { key: string; label: string | null; usd: string; share: string | null };
  second: string[];
}

export function rowLines(row: Row): RowLines {
  const second: string[] = [];
  if (row.unpriced_text) second.push(row.unpriced_text);
  if (row.per_landing !== undefined) second.push(row.per_landing);
  return { first: { key: row.key, label: row.label, usd: row.usd, share: row.share }, second };
}

/** The rows past the ten costliest, folded into one line: how many, their
 * dollars summed to the cent, and "<n> more tasks · <dollars>". */
export interface Fold {
  count: number;
  usd: number;
  text: string;
}

export interface CostView {
  /** The locale its words are in (the note's title follows it). */
  locale: Locale;
  total: string;
  unpriced: boolean;
  /** Said once for the window: how many of its tokens have no price, on
   * which models, and how to price them (SPAWN_MODEL_PRICES); null when
   * every token is priced. */
  unpriced_note: string | null;
  /** The same note with its counts compact ("275K of 385K tokens"), as the
   * page shows it (t505u P4); `unpriced_note` keeps them in full (scenario
   * 059 reads it) and is the note's title. */
  unpriced_note_compact: string | null;
  /** "<dollars> per landing (<n> landed)", or "no landing in the window". */
  per_landing: string;
  missions: Row[];
  /** The ten costliest tasks; the rest are in `tasks_more`. */
  tasks: Row[];
  /** The tasks past the ten costliest; null with ten or fewer. */
  tasks_more: Fold | null;
  /** The ten costliest agents; the rest are in `agents_more`. */
  agents: Row[];
  /** The agents past the ten costliest; null with ten or fewer. */
  agents_more: Fold | null;
  /** "Counted since <YYYY-MM-DD HH:MM> UTC" when the window starts before
   * the earliest message the record holds (its figures may be low); null
   * otherwise. */
  since: string | null;
}

const DOLLARS = new Intl.NumberFormat("en-US", {
  style: "currency",
  currency: "USD",
  minimumFractionDigits: 2,
  maximumFractionDigits: 2,
});

/** An amount of US dollars to the cent, grouped ("$0.94", "$1,234.57");
 * null "—"; zero "$0.00"; one that is not zero but rounds to $0.00
 * "<$0.01", never "$0.00". */
export function formatUsd(usd: number | null): string {
  if (usd === null || !Number.isFinite(usd)) return "—";
  if (usd === 0) return "$0.00";
  if (Math.abs(usd) < 0.005) return usd < 0 ? "-<$0.01" : "<$0.01";
  return DOLLARS.format(usd);
}

const TOKENS = new Intl.NumberFormat("en-US", { maximumFractionDigits: 0 });

/** A token count grouped the "en-US" way ("275,000"). */
export function formatTokens(tokens: number): string {
  return TOKENS.format(Number.isFinite(tokens) ? tokens : 0);
}

/** What a row with unpriced use says of it: "+ 220,000 tokens unpriced"
 * ("1 token"); null when it has none. */
export function unpricedText(tokens: number, locale: Locale = "en"): string | null {
  if (!Number.isFinite(tokens) || tokens <= 0) return null;
  return tr(locale, `+ ${formatTokens(tokens)} token 未定价`, `+ ${formatTokens(tokens)} token${tokens === 1 ? "" : "s"} unpriced`);
}

/** A row's unpriced badge, short enough to keep its dollars on the page:
 * "+485M unpriced" ([`compactCount`]); null when it has none. */
export function unpricedShort(tokens: number, locale: Locale = "en"): string | null {
  if (!Number.isFinite(tokens) || tokens <= 0) return null;
  return tr(locale, `+${compactCount(tokens)} 未定价`, `+${compactCount(tokens)} unpriced`);
}

/** The sentinel figure of an entry whose use was all on models with no
 * price, as the page shows it. */
export function unpricedWord(locale: Locale = "en"): string {
  return tr(locale, "未定价", "unpriced");
}

function count(value: unknown): number {
  return typeof value === "number" && Number.isFinite(value) ? value : 0;
}

function tokenSum(tokens: unknown): number {
  if (typeof tokens !== "object" || tokens === null) return 0;
  const record = tokens as Record<string, unknown>;
  return count(record.input) + count(record.output) + count(record.cache_write) + count(record.cache_read);
}

/** An entry's figure: its dollars, or "unpriced" when all its use was on
 * models with no price (it cost something no price says). */
function shown(entry: Partial<CostEntry> | null | undefined): { usd: string; unpriced: boolean; order: number; weight: number } {
  const usd = typeof entry?.usd === "number" && Number.isFinite(entry.usd) ? entry.usd : 0;
  const unpricedTokens = count(entry?.unpriced_tokens);
  const priced = tokenSum(entry?.tokens) - unpricedTokens;
  const unpriced = unpricedTokens > 0;
  const text = unpriced && priced <= 0 && usd === 0 ? "unpriced" : formatUsd(usd);
  return { usd: text, unpriced, order: usd, weight: unpricedTokens };
}

const COUNT = new Intl.NumberFormat("en-US");

/** What a landing cost in the window: "<dollars> per landing (<n>
 * landed)", the dollars as [`formatUsd`] says them; "no landing in the
 * window" when none landed. */
export function perLanding(entry: Partial<CostLandings> | null | undefined, locale: Locale = "en"): string {
  const landed = count(entry?.landed);
  if (landed <= 0) return tr(locale, "窗口内无落地", "no landing in the window");
  const per = entry?.usd_per_landing;
  const usd = typeof per === "number" && Number.isFinite(per) ? per : null;
  return tr(
    locale,
    `每次落地 ${formatUsd(usd)}（落地 ${COUNT.format(landed)} 次）`,
    `${formatUsd(usd)} per landing (${COUNT.format(landed)} landed)`,
  );
}

/** How many rows of tasks and of agents the page names; the rest fold. */
export const TOP_ROWS = 10;

/** A row's share of the window: its dollars over the window's, a whole
 * percent rounded to the nearest ("14%"); "<1%" when above zero and under
 * one percent; null when the window cost nothing priced. */
export function shareText(usd: number, windowUsd: number): string | null {
  if (!Number.isFinite(windowUsd) || windowUsd <= 0) return null;
  const percent = Number.isFinite(usd) ? (usd * 100) / windowUsd : 0;
  if (percent > 0 && percent < 1) return "<1%";
  return `${Math.round(percent) + 0}%`;
}

/** The rows past the first `top`, folded into one line: their count, their
 * dollars summed and rounded to the cent, and "<n> more <noun>s ·
 * <dollars>" ("1 more <noun>"); null when none is past them. */
const NOUN_ZH: Record<string, string> = { task: "任务", agent: "Agent", mission: "任务组" };

export function fold(dollars: number[], noun: string, top = TOP_ROWS, locale: Locale = "en"): Fold | null {
  const rest = dollars.slice(top);
  if (rest.length === 0) return null;
  const sum = rest.reduce((all, usd) => all + (Number.isFinite(usd) ? usd : 0), 0);
  const usd = Math.round(sum * 100) / 100 + 0;
  // Said from the sum itself, so a fold that cost under a cent reads
  // "<$0.01", never "$0.00".
  const text = tr(
    locale,
    `另 ${COUNT.format(rest.length)} 个${NOUN_ZH[noun] ?? noun} · ${formatUsd(sum)}`,
    `${COUNT.format(rest.length)} more ${noun}${rest.length === 1 ? "" : "s"} · ${formatUsd(sum)}`,
  );
  return { count: rest.length, usd, text };
}

/** Build `/api/cost` URL with window and optional positive mission filter. */
export function costApiUrl(window: string, missionId: number | null = null): string {
  const params = new URLSearchParams({ window });
  if (missionId !== null && Number.isInteger(missionId) && missionId > 0) {
    params.set("mission", String(missionId));
  }
  return `/api/cost?${params.toString()}`;
}

/** Deep link for a breakdown row (Missions -> ?mission, Tasks -> ?mission&task, Agents -> #/fleet/<id>). */
export function costRowHref(kind: "Missions" | "Tasks" | "Agents", row: Pick<Row, "key" | "mission_id">): string {
  if (kind === "Missions") {
    const match = /^#(\d+)$/.exec(row.key);
    return match ? `#/missions?mission=${match[1]}` : "#/missions";
  }
  if (kind === "Tasks") {
    const match = /^T(\d+)$/.exec(row.key);
    if (!match) return "#/missions";
    if (row.mission_id !== null && row.mission_id !== undefined && Number.isInteger(row.mission_id) && row.mission_id > 0) {
      return `#/missions?mission=${row.mission_id}&task=${match[1]}`;
    }
    return `#/missions?task=${match[1]}`;
  }
  return `#/fleet/${encodeURIComponent(row.key)}`;
}

/** The rows of a list, most costly first, each with its share of the
 * window's `windowUsd`, and each one's dollars in the same order; with
 * `landings` (a mission's), each carries its own dollars per landing. */
function rows<T>(
  entries: unknown,
  windowUsd: number,
  key: (entry: T) => string,
  label: (entry: T) => string | null = () => null,
  landings = false,
  locale: Locale = "en",
  missionId?: (entry: T) => number | null,
): { rows: Row[]; dollars: number[] } {
  if (!Array.isArray(entries)) return { rows: [], dollars: [] };
  const sorted = (entries as T[])
    .map((entry) => ({
      key: key(entry),
      label: label(entry),
      mission_id: missionId ? missionId(entry) : undefined,
      per_landing: landings ? perLanding(entry as Partial<CostLandings>, locale) : undefined,
      ...shown(entry as Partial<CostEntry>),
    }))
    .sort((a, b) => b.order - a.order || b.weight - a.weight || a.key.localeCompare(b.key));
  return {
    rows: sorted.map(({ key: id, label: named, mission_id, per_landing, usd, unpriced, weight, order }) => {
      const row: Row = {
        key: id,
        usd,
        unpriced,
        unpriced_tokens: weight,
        unpriced_text: unpricedText(weight, locale),
        unpriced_short: unpricedShort(weight, locale),
        label: named,
        share: shareText(order, windowUsd),
      };
      if (per_landing !== undefined) row.per_landing = per_landing;
      if (mission_id !== undefined && mission_id !== null) row.mission_id = mission_id;
      return row;
    }),
    dollars: sorted.map((entry) => entry.order),
  };
}

function taskLabel(entry: CostTask): string | null {
  const label = (entry as Partial<CostTask>).label;
  return typeof label === "string" && label.trim() !== "" ? label : null;
}

function missionName(entry: CostMission): string | null {
  const name = (entry as Partial<CostMission>).name;
  return typeof name === "string" && name.trim() !== "" ? name : null;
}

/** The window's note on what no price counts, said once: "275,000 of
 * 385,000 tokens (71%) ran on models with no price (bb-model-z): their
 * cost is not in these figures. Price them in SPAWN_MODEL_PRICES." Each
 * unpriced model is named, with its count when there are several; a priced
 * model is not. Counts are in full (`say`, [`formatTokens`]); pass
 * [`compactCount`] for the same note compact. Null when every token is priced. */
export function unpricedNote(
  answer: Partial<CostAnswer> | null | undefined,
  say: (tokens: number) => string = formatTokens,
  locale: Locale = "en",
): string | null {
  const unpriced = count(answer?.total?.unpriced_tokens);
  if (unpriced <= 0) return null;
  const all = tokenSum(answer?.total?.tokens);
  const models = (Array.isArray(answer?.models) ? answer.models : [])
    .map((model) => {
      const given = (model as Partial<CostModel>).unpriced_tokens;
      // An answer from before the rows carried their count: a model with
      // no price is unpriced in all its tokens.
      const tokens = typeof given === "number" ? count(given) : model?.usd === null ? tokenSum(model?.tokens) : 0;
      return { name: String(model?.model ?? ""), tokens };
    })
    .filter((model) => model.tokens > 0 && model.name !== "")
    .sort((a, b) => b.tokens - a.tokens || a.name.localeCompare(b.name));
  const share = all > 0 ? unpriced / all : 0;
  if (locale === "zh") {
    const percentZh = share >= 0.01 ? `${Math.round(share * 100)}%` : "不足 1%";
    const ofZh = all >= unpriced && all > 0 ? `（占 ${say(all)} 的 ${percentZh}）` : "";
    const namedZh =
      models.length === 1
        ? `（${models[0].name}）`
        : models.length > 1
          ? `（${models.map((model) => `${model.name} ${say(model.tokens)}`).join("、")}）`
          : "";
    return (
      `${say(unpriced)} 个 token${ofZh}运行在未定价的模型上${namedZh}：其费用未计入本页数字。` +
      `可在 SPAWN_MODEL_PRICES 中为其定价（每百万 token 美元价：input、output、cache_write、cache_read）。`
    );
  }
  const percent = share >= 0.01 ? `${Math.round(share * 100)}%` : "under 1%";
  const of = all >= unpriced && all > 0 ? ` of ${say(all)} tokens (${percent})` : " tokens";
  const named =
    models.length === 1
      ? ` (${models[0].name})`
      : models.length > 1
        ? ` (${models.map((model) => `${model.name} ${say(model.tokens)}`).join(", ")})`
        : "";
  const noun = models.length === 1 ? "a model" : "models";
  return (
    `${say(unpriced)}${of} ran on ${noun} with no price${named}: their cost is not in ` +
    `these figures. Price ${models.length === 1 ? "it" : "them"} in SPAWN_MODEL_PRICES ` +
    `(US dollars per million tokens: input, output, cache_write, cache_read).`
  );
}

function twoDigits(value: number): string {
  return String(value).padStart(2, "0");
}

/** The note of a window that starts before the record's first message:
 * "Counted since <YYYY-MM-DD HH:MM> UTC", to the minute; null when the
 * record holds nothing or counts from the window's start. */
export function countedSince(answer: Partial<CostAnswer> | null | undefined, locale: Locale = "en"): string | null {
  const counted = answer?.counted_since_ms;
  const since = answer?.since_ms;
  if (typeof counted !== "number" || !Number.isFinite(counted)) return null;
  if (typeof since !== "number" || !Number.isFinite(since) || since >= counted) return null;
  const at = new Date(counted);
  if (Number.isNaN(at.getTime())) return null;
  const day = `${at.getUTCFullYear()}-${twoDigits(at.getUTCMonth() + 1)}-${twoDigits(at.getUTCDate())}`;
  const minute = `${day} ${twoDigits(at.getUTCHours())}:${twoDigits(at.getUTCMinutes())} UTC`;
  return tr(locale, `自 ${minute} 起计（此前无记录，数字可能偏低）`, `Counted since ${minute}`);
}

/** The title of the cost page's unpriced note (t505u P4): the note with
 * every count in full (`unpriced_note`), a blank line, then how to price a
 * model. The page shows the note compact; this keeps it exact. */
export function unpricedNoteTitle(view: Pick<CostView, "unpriced_note"> & { locale?: Locale }): string {
  const hint = tr(
    view.locale ?? "en",
    "SPAWN_MODEL_PRICES 只覆盖同名内置价。用 spawn cost price set 登记的价格优先，自动补算未计价调用，保留已有费用。",
    "SPAWN_MODEL_PRICES is a JSON object overriding matching defaults. Prices from spawn cost price set take priority and fill missing costs without changing priced calls.",
  );
  return view.unpriced_note ? `${view.unpriced_note}\n\n${hint}` : hint;
}

/** The page's figures for one window's answer: the total, what a landing
 * cost and, once, the note on its unpriced tokens; each mission (`#<id>`,
 * with its name and its own dollars per landing), the ten costliest tasks (`T<id>`, with
 * its label) and agents (its id) with the rest of each folded into one
 * line, most costly first, each with its unpriced count and its share of
 * the window; and since when the record counts, when the window starts
 * before it. */
export function costView(answer: Partial<CostAnswer> | null | undefined, locale: Locale = "en"): CostView {
  const total = shown(answer?.total);
  const windowUsd = total.order;
  const missions = rows<CostMission>(answer?.missions, windowUsd, (entry) => `#${entry.mission}`, missionName, true, locale);
  const tasks = rows<CostTask>(
    answer?.tasks,
    windowUsd,
    (entry) => `T${entry.task}`,
    taskLabel,
    false,
    locale,
    (entry) => (typeof entry.mission === "number" && Number.isInteger(entry.mission) ? entry.mission : null),
  );
  const agents = rows<CostAgent>(answer?.agents, windowUsd, (entry) => String(entry.agent), () => null, false, locale);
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

// --- Per-execution usage coverage (GitHub #728): the remote agent jobs in
// the window, joined by execution id to the same cost record. A job with no
// usage is not $0: it says why it has none, and its actual paid amount is
// unknown without a provider receipt.

/** How many coverage rows the page lists; the API's own cap is larger. */
export const COVERAGE_ROWS_SHOWN = 50;

/** One coverage row as the page shows it. */
export interface CoverageRowView {
  key: string;
  execution: string;
  job: string;
  node: string | null;
  nodeVersion: string | null;
  engine: string | null;
  outcomeText: string;
  status: CoverageStatus;
  statusText: string;
  reasonText: string | null;
  mismatchText: string | null;
  attempts: number;
  /** The in-plan token use made compact ("12K"); "—" with no usage. */
  usageText: string;
  /** The price table's estimate of the recorded use: a figure, "unpriced"
   * when every recorded token is unpriced (never "$0.00"), or "—" when the
   * job has no usage at all (missing is not zero). */
  estimateText: string;
  /** "unknown (no receipt)" always: no provider receipt is read. */
  paidText: string;
  /** "+ 8,000 tokens unpriced"; null when all recorded use is priced or
   * there is none. */
  unpricedText: string | null;
}

/** The window's coverage as the page shows it. */
export interface CoverageView {
  total: number;
  withUsage: number;
  missing: number;
  /** "2 of 17 executions have usage (12%)". */
  headline: string;
  /** "15 missing: 5 unsupported, 4 reason unknown, 3 no execution record,
   * 3 run failed". */
  detail: string;
  /** Each job's outcome, with retries and model mismatches: "14 completed ·
   * 2 failed · 1 cancelled · 2 retried · 2 model mismatches". */
  outcomes: string;
  /** The table's column headings. */
  columns: { status: string; usage: string; estimate: string; paid: string };
  /** Why the paid column never reads as a figure. */
  paidNote: string;
  rows: CoverageRowView[];
  /** How many of the answer's rows the page lists. */
  shown: number;
  /** Whether the API (or the page) left rows out. */
  truncated: boolean;
}

const COVERAGE_STATUS_ZH: Record<CoverageStatus, string> = {
  collected: "已采集",
  collected_unpriced: "已采集·未定价",
  not_provided: "未提供",
  collection_failed: "采集失败",
};

const COVERAGE_STATUS_EN: Record<CoverageStatus, string> = {
  collected: "recorded",
  collected_unpriced: "recorded, unpriced",
  not_provided: "not provided",
  collection_failed: "collection failed",
};

const COVERAGE_REASON_ZH: Record<CoverageReason, string> = {
  unsupported: "不支持（无法读取原生用量）",
  unknown: "原因未知",
  no_execution: "无执行记录",
  failed: "运行失败",
};

const COVERAGE_REASON_EN: Record<CoverageReason, string> = {
  unsupported: "unsupported (no native usage to read)",
  unknown: "reason unknown",
  no_execution: "no execution record",
  failed: "run failed",
};

const OUTCOME_ZH: Record<string, string> = {
  completed: "已完成",
  failed: "失败",
  cancelled: "已取消",
  fallback_local: "本地回退",
};

const OUTCOME_EN: Record<string, string> = {
  completed: "completed",
  failed: "failed",
  cancelled: "cancelled",
  fallback_local: "fell back locally",
};

function coverageStatusText(status: CoverageStatus, locale: Locale): string {
  return locale === "zh" ? COVERAGE_STATUS_ZH[status] : COVERAGE_STATUS_EN[status];
}

function coverageReasonText(reason: CoverageReason, locale: Locale): string {
  return locale === "zh" ? COVERAGE_REASON_ZH[reason] : COVERAGE_REASON_EN[reason];
}

function outcomeText(outcome: string, locale: Locale): string {
  const words = locale === "zh" ? OUTCOME_ZH : OUTCOME_EN;
  return words[outcome] ?? outcome;
}

function coveragePercent(withUsage: number, total: number): string {
  if (total <= 0) return "0%";
  const share = withUsage / total;
  if (withUsage > 0 && share < 0.01) return "<1%";
  return `${Math.round(share * 100)}%`;
}

function coverageRowView(row: CostCoverageRow, locale: Locale): CoverageRowView {
  const tokens = tokenSum(row.tokens);
  const unpriced = count(row.unpriced_tokens);
  const priced = tokens - unpriced;
  const hasUsage = count(row.messages) > 0;
  const estimate = !hasUsage
    ? "—"
    : unpriced > 0 && priced <= 0
      ? unpricedWord(locale)
      : formatUsd(typeof row.estimate_usd === "number" ? row.estimate_usd : 0);
  const reported = Array.isArray(row.reported_models) ? row.reported_models : [];
  const mismatch = row.model_mismatch === true;
  return {
    key: String(row.job || row.execution || ""),
    execution: String(row.execution ?? ""),
    job: String(row.job ?? ""),
    node: row.node ?? null,
    nodeVersion: row.node_version ?? null,
    engine: row.engine ?? null,
    outcomeText: outcomeText(String(row.outcome ?? ""), locale),
    status: row.coverage,
    statusText: coverageStatusText(row.coverage, locale),
    reasonText: row.reason ? coverageReasonText(row.reason, locale) : null,
    mismatchText: mismatch
      ? tr(
          locale,
          `模型标识不符：请求 ${row.requested_model ?? "?"}，上报 ${reported.join("、")}`,
          `model mismatch: requested ${row.requested_model ?? "?"}, reported ${reported.join(", ")}`,
        )
      : null,
    attempts: count(row.attempts),
    usageText: hasUsage ? compactCount(tokens) : "—",
    estimateText: estimate,
    paidText: tr(locale, "未知（无回执）", "unknown (no receipt)"),
    unpricedText: unpricedText(unpriced, locale),
  };
}

/** The window's per-execution coverage (GitHub #728), from the answer's
 * `coverage`: the denominator and the collected/unpriced/not-provided/
 * collection-failed split, why each missing job has none, each job's
 * recorded use, the price table's estimate, and the actual paid amount
 * (unknown: no receipt is read, never zero). A job with no usage reads "—",
 * never "$0.00". */
export function coverageView(
  answer: Partial<CostAnswer> | null | undefined,
  locale: Locale = "en",
): CoverageView {
  const coverage = answer?.coverage;
  const total = count(coverage?.total);
  const withUsage = count(coverage?.with_usage);
  const missing = count(coverage?.missing);
  const percent = coveragePercent(withUsage, total);
  const reasons: Partial<Record<CoverageReason, number>> = coverage?.reasons ?? {};
  const reasonBits = (
    [
      ["unsupported", tr(locale, "不支持", "unsupported")],
      ["unknown", tr(locale, "原因未知", "reason unknown")],
      ["no_execution", tr(locale, "无执行记录", "no execution record")],
      ["failed", tr(locale, "运行失败", "run failed")],
    ] as [CoverageReason, string][]
  )
    .filter(([reason]) => count(reasons[reason]) > 0)
    .map(([reason, word]) => `${count(reasons[reason])} ${word}`);
  const outcomes: Record<string, number> = coverage?.outcomes ?? {};
  const outcomeBits = [
    `${count(outcomes.completed)} ${outcomeText("completed", locale)}`,
    `${count(outcomes.failed)} ${outcomeText("failed", locale)}`,
    `${count(outcomes.cancelled)} ${outcomeText("cancelled", locale)}`,
  ];
  if (count(outcomes.fallback_local) > 0) {
    outcomeBits.push(`${count(outcomes.fallback_local)} ${outcomeText("fallback_local", locale)}`);
  }
  if (count(coverage?.retried) > 0) {
    outcomeBits.push(`${count(coverage?.retried)} ${tr(locale, "重试", "retried")}`);
  }
  if (count(coverage?.model_mismatch) > 0) {
    outcomeBits.push(`${count(coverage?.model_mismatch)} ${tr(locale, "模型标识不符", "model mismatches")}`);
  }
  const all = Array.isArray(coverage?.executions) ? coverage.executions : [];
  const rows = all.slice(0, COVERAGE_ROWS_SHOWN).map((row) => coverageRowView(row, locale));
  return {
    total,
    withUsage,
    missing,
    headline: tr(
      locale,
      `共 ${total} 次执行，${withUsage} 次有用量（${percent}）`,
      `${withUsage} of ${total} executions have usage (${percent})`,
    ),
    detail: tr(
      locale,
      `缺失 ${missing}：${reasonBits.length > 0 ? reasonBits.join("、") : "—"}`,
      `${missing} missing: ${reasonBits.length > 0 ? reasonBits.join(", ") : "—"}`,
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
    rows,
    shown: rows.length,
    truncated: coverage?.truncated === true || all.length > rows.length,
  };
}

// --- The dashboard (GitHub #64): four tiles, the trend, the budgets and the
// models ranked, from the same answer. Presentation only. The missions are
// not ranked here: the page's one mission breakdown is costView's, with each
// mission's dollars per landing. Unpriced use is said once, by the page's
// note (costView's `unpriced_note`), not again on the tiles.

/** One tile of the KPI row: its value as shown, the line under it, and its
 * hover. */
export interface Tile {
  value: string;
  detail: string;
  title: string;
}

/** One step of the trend: its bar's height (0-100, of the costliest step),
 * whether it holds use with no price, and its words for the hover. */
export interface TrendBar {
  label: string;
  title: string;
  height: number;
  unpriced: boolean;
}

/** A mission's daily budget as a gauge: how full (0-100, capped), and
 * `over` exactly when the alert fires (spend at or past the budget). */
export interface BudgetGauge {
  key: string;
  label: string | null;
  text: string;
  percent: string;
  width: number;
  over: boolean;
}

/** One ranked bar: its row, and its width (0-100) as its share of the
 * window's priced dollars. A row with use on no price (`unpriced`) keeps
 * its mark; one of only such use has width 0 and reads "unpriced". */
export interface RankBar extends Row {
  width: number;
}

export interface Dashboard {
  spend: Tile;
  tokens: Tile;
  cache: Tile;
  landing: Tile;
  trend: TrendBar[];
  /** What the trend's steps are: "hours back from now, UTC" or "days
   * back from now, UTC". */
  trend_note: string;
  /** How many steps had use with no price (not in their bar's height). */
  trend_unpriced: number;
  budgets: BudgetGauge[];
  models: RankBar[];
}

/** How many bars the model ranking shows. */
export const TOP_BARS = 5;

function finiteOr(value: unknown, otherwise: number): number {
  return typeof value === "number" && Number.isFinite(value) ? value : otherwise;
}

/** A window's length in words: "24 h", "7 days". */
function lengthWords(answer: Partial<CostAnswer> | null | undefined, locale: Locale = "en"): string {
  const length = finiteOr(answer?.until_ms, 0) - finiteOr(answer?.since_ms, 0);
  if (length > 0 && length <= 86_400_000) {
    const hours = Math.round(length / 3_600_000);
    return tr(locale, `${hours} 小时`, `${hours} h`);
  }
  if (length > 86_400_000) {
    const days = Math.round(length / 86_400_000);
    return tr(locale, `${days} 天`, `${days} days`);
  }
  return String(answer?.window ?? tr(locale, "窗口", "window"));
}

/** The spend's change against the previous window of equal length:
 * "▲ 23% vs previous 24 h", "▼ 8% …", "same as previous 24 h"; when the
 * previous window cost nothing priced, its amount ("previous 24 h:
 * $0.00"); null with no previous window in the answer. */
export function spendDelta(answer: Partial<CostAnswer> | null | undefined, locale: Locale = "en"): string | null {
  const previous = answer?.previous;
  if (!previous || typeof previous !== "object") return null;
  const now = finiteOr(answer?.total?.usd, 0);
  const before = finiteOr(previous.total?.usd, 0);
  const length = lengthWords(answer, locale);
  if (before <= 0) {
    const was = shown(previous.total).usd;
    const figure = was === "unpriced" ? unpricedWord(locale) : was;
    return tr(locale, `前 ${length}：${figure}`, `previous ${length}: ${figure}`);
  }
  const percent = Math.round(((now - before) * 100) / before);
  if (percent === 0) return tr(locale, `与前 ${length} 持平`, `same as previous ${length}`);
  const arrow = percent > 0 ? "▲" : "▼";
  return tr(locale, `${arrow} ${Math.abs(percent)}% 较前 ${length}`, `${arrow} ${Math.abs(percent)}% vs previous ${length}`);
}

function tokenParts(entry: Partial<CostEntry> | null | undefined) {
  const t = (entry?.tokens ?? {}) as Partial<CostTokens>;
  return { input: count(t.input), cache_read: count(t.cache_read), all: tokenSum(entry?.tokens) };
}

/** The cache-read share: cache_read / (cache_read + input), a whole
 * percent ("<1%" above zero, ">99%" below all); "—" when neither was read. */
export function cacheShare(entry: Partial<CostEntry> | null | undefined): string {
  const { input, cache_read } = tokenParts(entry);
  const read = cache_read + input;
  if (read <= 0) return "—";
  // Not all of it: never "100%" (99.6% rounds there), as "<1%" is never 0%.
  if (cache_read < read && (cache_read * 100) / read >= 99.5) return ">99%";
  return shareText(cache_read, read) ?? "—";
}

const HOUR_MS = 3_600_000;

/** A time to the minute, UTC: "2026-11-16 06:45"; "" when not a time. */
function utcMinute(ms: number): string {
  const at = new Date(ms);
  if (Number.isNaN(at.getTime())) return "";
  return at.toISOString().slice(0, 16).replace("T", " ");
}

/** A step's label on the axis. The steps run back from the answer's
 * `until_ms` (now), not on clock hours or calendar days (rev-j's n1), so
 * the label is the step's own start, UTC: "06:45" in a step of an hour or
 * less, "11-16" (its start's day) in a longer one, its full span in the
 * bar's title. */
function stepLabel(sinceMs: number, stepMs: number): string {
  const minute = utcMinute(sinceMs);
  if (minute === "") return "";
  return stepMs <= HOUR_MS ? minute.slice(11) : minute.slice(5, 10);
}

/** The trend's bars: each step's height of the costliest step's (a step
 * that cost anything at least 2, so it never looks empty), and its hover:
 * "<start> – <end> UTC: $1.20", to the minute, with its unpriced count
 * when it has one. */
export function trendBars(answer: Partial<CostAnswer> | null | undefined, locale: Locale = "en"): TrendBar[] {
  const steps = Array.isArray(answer?.trend) ? answer.trend : [];
  const step = finiteOr(answer?.trend_step_ms, HOUR_MS);
  const until = finiteOr(answer?.until_ms, Number.POSITIVE_INFINITY);
  const top = steps.reduce((max, s) => Math.max(max, finiteOr(s?.usd, 0)), 0);
  return steps.map((s) => {
    const usd = finiteOr(s?.usd, 0);
    const unpricedTokens = count(s?.unpriced_tokens);
    const since = finiteOr(s?.since_ms, 0);
    const extra = unpricedText(unpricedTokens, locale);
    return {
      label: stepLabel(since, step),
      title: `${utcMinute(since)} – ${utcMinute(Math.min(since + step, until))} UTC: ${formatUsd(usd)}${extra ? ` ${extra}` : ""}`,
      height: top > 0 && usd > 0 ? Math.max(2, Math.round((usd * 100) / top)) : 0,
      unpriced: unpricedTokens > 0,
    };
  });
}

/** Each mission's daily budget as a gauge, named as the mission rows name
 * it: "$3.20 of $5.00 today (UTC)", "64%"; `over` at or past the budget,
 * the `cost_budget` alert's rule. A budget not above zero is no gauge. */
export function budgetGauges(answer: Partial<CostAnswer> | null | undefined, locale: Locale = "en"): BudgetGauge[] {
  const budgets = Array.isArray(answer?.budgets) ? answer.budgets : [];
  const names = new Map<number, string | null>();
  for (const m of Array.isArray(answer?.missions) ? answer.missions : []) names.set(m.mission, missionName(m));
  return budgets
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

function bars(rowsOf: Row[], dollars: number[], windowUsd: number): RankBar[] {
  return rowsOf.slice(0, TOP_BARS).map((row, index) => ({
    ...row,
    // A row of only unpriced use has no share of the dollars to say: "0%"
    // would read as costing nothing.
    share: row.usd === "unpriced" ? null : row.share,
    width: windowUsd > 0 ? Math.min(100, Math.max(0, (finiteOr(dollars[index], 0) * 100) / windowUsd)) : 0,
  }));
}

/** The dashboard of one window's answer: the four tiles (spend with its
 * change, tokens with the priced part, the cache-read share, the cost of a
 * landed task), the trend, the budget gauges, and the top models as bars of
 * their share. */
export function dashboard(answer: Partial<CostAnswer> | null | undefined, locale: Locale = "en"): Dashboard {
  const total = shown(answer?.total);
  const windowUsd = total.order;
  const { all, input, cache_read } = tokenParts(answer?.total);
  const unpricedTokens = count(answer?.total?.unpriced_tokens);
  const landed = count(answer?.landed);
  const perLandingUsd = answer?.usd_per_landing;
  const models = rows<CostModel>(answer?.models, windowUsd, (entry) => String(entry.model), () => null, false, locale);
  const trend = trendBars(answer, locale);
  const step = finiteOr(answer?.trend_step_ms, HOUR_MS);
  return {
    spend: {
      value: total.usd === "unpriced" ? unpricedWord(locale) : total.usd,
      detail: spendDelta(answer, locale) ?? tr(locale, `近 ${lengthWords(answer, locale)}`, `last ${lengthWords(answer)}`),
      title: tr(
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
      value: cacheShare(answer?.total),
      detail: tr(
        locale,
        `${compactCount(cache_read + input)} 中 ${compactCount(cache_read)} 命中缓存`,
        `${compactCount(cache_read)} of ${compactCount(cache_read + input)} read from cache`,
      ),
      title: tr(locale, "cache read token ÷（cache read + input token）", "Cache-read tokens over cache-read plus input tokens"),
    },
    landing: {
      value: landed > 0 ? formatUsd(finiteOr(perLandingUsd, Number.NaN)) : "—",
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
    trend_note:
      step <= HOUR_MS
        ? tr(locale, "按小时从现在回溯，UTC", "hours back from now, UTC")
        : tr(locale, "按天从现在回溯，UTC", "days back from now, UTC"),
    trend_unpriced: trend.filter((bar) => bar.unpriced).length,
    budgets: budgetGauges(answer, locale),
    models: bars(models.rows, models.dollars, windowUsd),
  };
}

/** Formatted summary and execution audit rows for `CostReconciliation`. */
export interface ReconciliationView {
  status_label: string;
  reconciled: boolean;
  estimated: string;
  actual: string;
  delta: string;
  unreconciled_note: string | null;
  documents: Array<{
    key: string;
    source: string;
    document_id: string;
    actual_amount: string;
    actual_usd: string;
    delta_usd: string;
    period_label: string;
    ingested_label: string;
    status_label: string;
  }>;
  executions: Array<{
    execution: string;
    task_id: number | null;
    requested_model: string;
    reported_model: string;
    attested_model: string;
    model_mismatch: boolean;
    usage_sources: string;
    missing_reason: string | null;
    estimated_usd: string;
    allocated_actual_usd: string;
    potential_duplicate_charge: boolean;
    duplicate_charge_title: string | undefined;
  }>;
  truncated_note: string | null;
}

function statusText(status: string, locale: Locale): string {
  switch (status) {
    case "reconciled":
      return tr(locale, "已对账", "Reconciled");
    case "unreconciled_no_bill":
      return tr(locale, "未对账（无账单）", "Unreconciled (no bill)");
    case "unreconciled_missing_fx":
      return tr(locale, "未对账（缺汇率）", "Unreconciled (missing FX)");
    case "unreconciled_unpriced":
      return tr(locale, "未对账（用量未定价）", "Unreconciled (unpriced)");
    default:
      return tr(locale, "未对账", "Unreconciled");
  }
}

function formatSignedUsd(value: number | null | undefined): string {
  if (typeof value !== "number" || !Number.isFinite(value)) return "—";
  if (value === 0) return "$0.00";
  const prefix = value > 0 ? "+" : "-";
  return `${prefix}${formatUsd(Math.abs(value))}`;
}

function formatOptUsd(value: number | null | undefined): string {
  if (typeof value !== "number" || !Number.isFinite(value)) return "—";
  return formatUsd(value);
}

function formatIsoDay(ms: number): string {
  return Number.isFinite(ms) ? new Date(ms).toISOString().slice(0, 16).replace("T", " ") + "Z" : "—";
}

/** Build the Cost page's model-attestation and bill-reconciliation view
 * model (GitHub #733). Never invents a vendor or replaces missing actual
 * spend with $0. */
export function reconciliationView(
  answer: Partial<CostAnswer> | null | undefined,
  locale: Locale = "en",
): ReconciliationView | null {
  const rec = answer?.reconciliation;
  if (!rec) return null;
  const reasons = rec.summary.unreconciled_reasons ?? [];
  const allExecs = rec.executions ?? [];
  const shownExecs = allExecs.slice(0, 25);
  const total = count(rec.total);
  return {
    status_label: statusText(rec.summary.status, locale),
    reconciled: rec.summary.status === "reconciled",
    estimated: formatOptUsd(rec.summary.estimated_usd),
    actual: formatOptUsd(rec.summary.actual_usd),
    delta: formatSignedUsd(rec.summary.delta_usd),
    unreconciled_note: reasons.length > 0 ? reasons.join(", ") : null,
    documents: (rec.documents ?? []).map((doc) => ({
      key: `${doc.source}:${doc.document_id}`,
      source: doc.source,
      document_id: doc.document_id,
      actual_amount: `${doc.actual_amount} ${doc.currency}`,
      actual_usd: formatOptUsd(doc.actual_usd),
      delta_usd: formatSignedUsd(doc.delta_usd),
      period_label: `${formatIsoDay(doc.period_start_ms)} → ${formatIsoDay(doc.period_end_ms)}`,
      ingested_label: formatIsoDay(doc.ingested_at_ms),
      status_label: statusText(doc.status, locale),
    })),
    executions: shownExecs.map((row) => ({
      execution: row.execution,
      task_id: row.task_id,
      requested_model: row.requested_model ?? "—",
      reported_model: row.reported_model ?? "—",
      attested_model: row.attested_model ?? "—",
      model_mismatch: Boolean(row.model_mismatch),
      usage_sources: (row.usage_sources ?? []).join(", ") || "—",
      missing_reason: row.missing_reason,
      estimated_usd: formatOptUsd(row.estimated_usd),
      allocated_actual_usd: formatOptUsd(row.allocated_actual_usd),
      potential_duplicate_charge: Boolean(row.potential_duplicate_charge),
      duplicate_charge_title:
        row.potential_duplicate_charge && (row.duplicate_charge_chain ?? []).length > 0
          ? row.duplicate_charge_chain.join(" → ")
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
