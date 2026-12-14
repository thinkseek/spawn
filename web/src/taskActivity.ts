// Delivered-task activity and liveness model (aligned with spawn-android FleetLivenessModel).
import { isRecord, readEnumOrNull, readOptionalNumber as finite } from "./wire.ts";

export interface TaskActivity {
  since_ms: number;
  at_ms: number | null;
  event: string | null;
  tool_calls: number;
}

export const QUIET_MS = 10 * 60_000;
export const STALLED_MS = 20 * 60_000;

const LIVENESS_STATES = [
  "active_working",
  "briefed_quiet",
  "stalled",
  "waiting_review",
  "terminal",
] as const;
export type TaskLivenessState = (typeof LIVENESS_STATES)[number];

export interface TaskLivenessView {
  state: TaskLivenessState;
  label: string;
  tone: "success" | "info" | "warning" | "muted";
  pulse: boolean;
  lastEventAtMs: number | null;
  silenceMs: number | null;
}

export const normalizeTaskLivenessState = (value: unknown): TaskLivenessState | null =>
  readEnumOrNull(value, LIVENESS_STATES);

export function normalizeActivity(value: unknown): TaskActivity | null {
  if (!isRecord(value)) return null;
  const since = finite(value.since_ms);
  if (since === null) return null;
  const at = finite(value.at_ms);
  return {
    since_ms: since,
    at_ms: at,
    event: at !== null && typeof value.event === "string" ? value.event : null,
    tool_calls: Math.max(0, finite(value.tool_calls) ?? 0),
  };
}

export function spanWords(ms: number): string {
  const seconds = Math.max(0, Math.floor(ms / 1000));
  if (seconds < 60) return `${seconds}s`;
  const minutes = Math.floor(seconds / 60);
  return minutes < 60 ? `${minutes}m` : `${Math.floor(minutes / 60)}h ${minutes % 60}m`;
}

export function activityLine(
  activity: TaskActivity,
  now: number,
  locale: "zh" | "en" = "en",
): { text: string; warning: boolean } {
  const zh = locale === "zh";
  const count = activity.tool_calls;
  const calls = zh
    ? `交付后 ${count} 次工具调用`
    : `${count} tool call${count === 1 ? "" : "s"} since delivery`;
  if (activity.at_ms === null) {
    const since = now - activity.since_ms;
    return {
      text: zh
        ? `交付后 ${spanWords(since)} 无输出`
        : `no output in the ${spanWords(since)} since delivery`,
      warning: since >= QUIET_MS,
    };
  }
  const quiet = now - activity.at_ms;
  const event = activity.event !== null ? ` (${activity.event})` : "";
  return {
    text: zh
      ? `最近输出于 ${spanWords(quiet)} 前${event} · ${calls}`
      : `last output ${spanWords(quiet)} ago${event} · ${calls}`,
    warning: quiet >= QUIET_MS,
  };
}

const LIVENESS_EN: Record<string, string> = {
  实时推进: "Working",
  "已下发·静默": "Delivered · quiet",
  静默运行: "Quiet",
  疑似停滞: "Possibly stalled",
  待审核: "Awaiting review",
  已结束: "Ended",
  待下发: "Not yet delivered",
};

export const livenessLabel = (
  view: Pick<TaskLivenessView, "label">,
  locale: "zh" | "en",
): string => (locale === "zh" ? view.label : (LIVENESS_EN[view.label] ?? view.label));

const LIVENESS_META: Record<
  Exclude<TaskLivenessState, "briefed_quiet">,
  Pick<TaskLivenessView, "label" | "tone" | "pulse">
> = {
  active_working: { label: "实时推进", tone: "success", pulse: true },
  stalled: { label: "疑似停滞", tone: "warning", pulse: false },
  waiting_review: { label: "待审核", tone: "muted", pulse: false },
  terminal: { label: "已结束", tone: "muted", pulse: false },
};

export function taskLiveness(
  task: {
    state: string;
    activity: TaskActivity | null;
    stages?: ReadonlyArray<{ at_ms: number | null }>;
    updated_at_ms?: number | null;
    created_at_ms?: number | null;
    last_event_at_ms?: number | null;
    silence_ms?: number | null;
    liveness_state?: TaskLivenessState | null;
  },
  gated = false,
  now = Date.now(),
): TaskLivenessView {
  const stageMax = (task.stages ?? []).reduce<number | null>(
    (max, s) => (s.at_ms !== null && (max === null || s.at_ms > max) ? s.at_ms : max),
    null,
  );
  const fallbackTs =
    task.last_event_at_ms ?? stageMax ?? task.updated_at_ms ?? task.created_at_ms ?? null;
  const view = (
    state: TaskLivenessState,
    label: string,
    tone: TaskLivenessView["tone"],
    pulse = false,
    lastEventAtMs = fallbackTs,
    silenceMs: number | null = null,
  ): TaskLivenessView => ({ state, label, tone, pulse, lastEventAtMs, silenceMs });

  if (task.state === "landed" || task.state === "cancelled" || (task.state === "accepted" && !gated))
    return view("terminal", "已结束", "muted");
  if (
    task.state === "reported" ||
    task.state === "revise" ||
    task.state === "landing" ||
    task.state === "accepted"
  )
    return view("waiting_review", "待审核", "muted");
  if (task.state !== "delivered") return view("briefed_quiet", "待下发", "info");

  const engineAtMs = task.activity?.at_ms ?? null;
  const lastEventAtMs = engineAtMs ?? task.activity?.since_ms ?? fallbackTs;
  const silenceMs =
    lastEventAtMs !== null ? Math.max(0, now - lastEventAtMs) : (task.silence_ms ?? null);

  const state: TaskLivenessState =
    silenceMs !== null && silenceMs >= STALLED_MS
      ? "stalled"
      : (task.activity !== null && engineAtMs === null) ||
          (silenceMs !== null && silenceMs >= QUIET_MS)
        ? "briefed_quiet"
        : engineAtMs !== null
          ? "active_working"
          : (task.liveness_state ?? "briefed_quiet");

  if (state === "briefed_quiet") {
    return view(
      "briefed_quiet",
      task.activity && engineAtMs === null ? "已下发·静默" : "静默运行",
      "info",
      false,
      lastEventAtMs,
      silenceMs,
    );
  }
  const meta = LIVENESS_META[state];
  return view(state, meta.label, meta.tone, meta.pulse, lastEventAtMs, silenceMs);
}
