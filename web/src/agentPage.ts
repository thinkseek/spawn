// Agent page display trims: judgement line, runs, elapsed time, and history clocks.

export interface JudgementLike {
  judge: string;
  state: string;
  reason: string | null;
  rules_state: string | null;
  attention: boolean | null;
}

export interface RecordLike {
  session_seq: number | null;
  recorded_at_ms: number | null;
  observation: JudgementLike;
}

export interface JudgementRun<R extends RecordLike> {
  records: R[];
  newestAt: number | null;
  oldestAt: number | null;
}

const SHORT_REASON: Record<string, string> = { JUDGE_UNAVAILABLE: "judge unavailable" };
const STATE_ZH: Record<string, string> = {
  WORKING: "工作中",
  WAITING: "等待",
  BLOCKED: "受阻",
  COMPLETED: "已完成",
  UNKNOWN: "未知",
};
type Lang = "zh" | "en";

export function judgeName(judge: string, locale: Lang = "en"): string {
  const key = judge.toLowerCase();
  if (key === "rules") return locale === "zh" ? "规则" : "Rules";
  return key === "jev" ? "Jev" : judge;
}

const stateWord = (state: string, locale: Lang = "en"): string =>
  locale === "zh" ? (Object.hasOwn(STATE_ZH, state.toUpperCase()) ? STATE_ZH[state.toUpperCase()] : state.toLowerCase()) : state.toLowerCase();

export const judgementSpeaks = (j: JudgementLike): boolean =>
  (j.rules_state !== null && j.rules_state !== j.state) || j.attention === true;

export function judgementLine(
  j: JudgementLike,
  reasonWords: (reason: string | null) => string | null,
  locale: Lang = "en",
): string {
  const head = `${judgeName(j.judge, locale)}: ${stateWord(j.state, locale)}`;
  const reason = j.reason ? (Object.hasOwn(SHORT_REASON, j.reason) ? SHORT_REASON[j.reason] : reasonWords(j.reason)) : null;
  return reason ? `${head} · ${reason.charAt(0).toLowerCase()}${reason.slice(1)}` : head;
}

const sameJudgement = (a: JudgementLike, b: JudgementLike): boolean =>
  a.judge.toLowerCase() === b.judge.toLowerCase() &&
  a.state === b.state &&
  a.reason === b.reason &&
  !judgementSpeaks(a) &&
  !judgementSpeaks(b);

export function judgementRuns<R extends RecordLike>(records: readonly R[]): JudgementRun<R>[] {
  const runs: JudgementRun<R>[] = [];
  for (const r of records) {
    const last = runs.at(-1);
    if (last && sameJudgement(last.records[0].observation, r.observation)) {
      last.records.push(r);
      last.oldestAt = r.recorded_at_ms ?? last.oldestAt;
    } else {
      runs.push({ records: [r], newestAt: r.recorded_at_ms, oldestAt: r.recorded_at_ms });
    }
  }
  return runs;
}

export function runLabel<R extends RecordLike>(
  run: JudgementRun<R>,
  clock: (ms: number | null) => string,
  locale: Lang = "en",
): string {
  const first = run.records[0].observation;
  const state =
    locale === "zh"
      ? stateWord(first.state, locale)
      : first.state.charAt(0) + first.state.slice(1).toLowerCase();
  const head = `${judgeName(first.judge, locale)} · ${state}`;
  if (run.records.length === 1) return `${head}, ${clock(run.newestAt)}`;
  const span =
    run.oldestAt === run.newestAt
      ? clock(run.newestAt)
      : `${clock(run.oldestAt)}–${clock(run.newestAt)}`;
  return `${head} ×${run.records.length}, ${span}`;
}

export function forHowLong(
  since: number | null,
  now: number,
  locale: Lang = "en",
): string | null {
  if (since === null || !Number.isFinite(since) || since > now) return null;
  const zh = locale === "zh";
  const minutes = Math.floor((now - since) / 60_000);
  if (minutes < 1) return zh ? "不到 1 分钟" : "for under a minute";
  if (minutes < 60) return zh ? `已 ${minutes} 分钟` : `for ${minutes} min`;
  const hours = Math.floor(minutes / 60);
  if (hours < 48) return zh ? `已 ${hours} 小时` : `for ${hours} h`;
  const days = Math.floor(hours / 24);
  return zh ? `已 ${days} 天` : `for ${days} d`;
}

export interface HeldTask {
  task_id: number | null;
  title: string | null;
  open?: boolean;
  label?: string;
}

export function taskLine(held: HeldTask | null, taskTitle: string | null): string | null {
  const title = (held?.title ?? taskTitle ?? "").trim() || null;
  const id = held?.task_id ?? null;
  const line = id === null ? title : title ? `T${id} · ${title}` : `T${id}`;
  if (line === null || held?.open !== false) return line;
  return `Last task: ${line}${held.label ? ` (${held.label})` : ""}`;
}

export function summaryTask(
  agent: { task: string | null; task_title: string | null },
  held: HeldTask | null,
): { input: string } | { task: string } | null {
  if (agent.task?.trim()) return { input: agent.task };
  const line = taskLine(held, agent.task_title);
  return line ? { task: line } : null;
}

const WEEKDAYS = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
const MONTHS = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];

export function historyClock(
  ms: number | null,
  now: number,
  clock: (ms: number | null) => string,
): string {
  if (ms === null || !Number.isFinite(ms)) return clock(ms);
  const at = new Date(ms);
  const today = new Date(now);
  const startOf = (d: Date) => new Date(d.getFullYear(), d.getMonth(), d.getDate()).getTime();
  const days = Math.round((startOf(today) - startOf(at)) / 86_400_000);
  if (days === 0) return clock(ms);
  if (days > 0 && days < 7) return `${WEEKDAYS[at.getDay()]} ${clock(ms)}`;
  return `${MONTHS[at.getMonth()]} ${at.getDate()} ${clock(ms)}`;
}
