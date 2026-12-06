/* What the session's latest execution says, as text: one line for the
 * header and labelled fields for the phone drawer, whose readers have no
 * hover, so the id and the start are fields there, never a tooltip only
 * (rev-f F3 on 54a632c9). Pure, tested in web/test/executionFacts.test.ts.
 * English by default; the views pass the page's locale. */

import type { Execution } from "./api.ts";
import { clockTime, formatDuration, relativeTime } from "./format.ts";
import type { Locale } from "./i18n.ts";

const WORDS = {
  execution: { zh: "执行", en: "execution" },
  running: { zh: "运行中", en: "running" },
  noExit: { zh: "无退出码", en: "no exit code" },
  exited: { zh: "退出码", en: "exited" },
} as const;

const FIELD = {
  execution: { zh: "执行 ID", en: "Execution" },
  engine: { zh: "引擎", en: "Engine" },
  started: { zh: "开始", en: "Started" },
  running: { zh: "已运行", en: "Running" },
  duration: { zh: "耗时", en: "Duration" },
  exit: { zh: "退出码", en: "Exit" },
  cause: { zh: "原因", en: "Cause" },
} as const;

/** The header's line: "<engine> · running 12m", or "<engine> · exited 0 · 3m ·
 * stopped". `now` is the clock a running one is measured to. */
export function executionLine(execution: Execution, now: number, locale: Locale = "en"): string[] {
  const engine = execution.engine?.trim() ?? "";
  const parts: string[] = [engine || WORDS.execution[locale]];
  if (execution.ended_at_ms === null) {
    parts.push(`${WORDS.running[locale]} ${formatDuration(now - execution.started_at_ms)}`);
  } else {
    parts.push(
      execution.exit_code === null ? WORDS.noExit[locale] : `${WORDS.exited[locale]} ${execution.exit_code}`,
    );
    parts.push(formatDuration(execution.duration_ms));
    if (execution.cause) parts.push(execution.cause);
  }
  return parts;
}

/** The drawer's fields: the line's facts plus the id and the start, which
 * the header keeps on hover. The first field is always the execution id. */
export function executionFields(
  execution: Execution,
  now: number,
  locale: Locale = "en",
): Array<[string, string]> {
  const engine = execution.engine?.trim() ?? "";
  const running = execution.ended_at_ms === null;
  const fields: Array<[string, string]> = [
    [FIELD.execution[locale], execution.execution_id],
    [FIELD.engine[locale], engine || "—"],
    [
      FIELD.started[locale],
      `${relativeTime(execution.started_at_ms, locale, now)} · ${clockTime(execution.started_at_ms)}`,
    ],
    [
      running ? FIELD.running[locale] : FIELD.duration[locale],
      running ? formatDuration(now - execution.started_at_ms) : formatDuration(execution.duration_ms),
    ],
  ];
  if (!running) {
    fields.push([FIELD.exit[locale], execution.exit_code === null ? WORDS.noExit[locale] : String(execution.exit_code)]);
    if (execution.cause) fields.push([FIELD.cause[locale], execution.cause]);
  }
  return fields;
}
