import { useEffect } from "react";

import { appStore } from "./appStore.ts";
import { useResource } from "./framework/react.ts";
import type { PollResult } from "./storePoll.ts";
import { normalizeTaskDetail, type RsiTaskDetail } from "./rsi.ts";
import type { LiveSignal, LiveTopic } from "./stream.ts";

export function taskGateUrl(task: number | string): string {
  return `/api/tasks/${encodeURIComponent(String(task))}/gate`;
}

export const TASK_GATE_ACTIVE_INTERVAL_MS = 5_000;
export const TASK_GATE_SETTLED_INTERVAL_MS = 600_000;

export function useTaskGateDetail(task: number | string, settled: boolean): PollResult<RsiTaskDetail> {
  const url = taskGateUrl(task);
  const intervalMs = settled ? TASK_GATE_SETTLED_INTERVAL_MS : TASK_GATE_ACTIVE_INTERVAL_MS;

  appStore.register<RsiTaskDetail>({
    url,
    normalize: normalizeTaskDetail,
    topics: ["missions"],
    intervalMs,
    liveIntervalMs: intervalMs,
  });

  const snapshot = useResource<RsiTaskDetail, LiveSignal, LiveTopic>(appStore, url);

  useEffect(() => {
    appStore.configureCadence(url, { intervalMs, liveIntervalMs: intervalMs });
  }, [url, intervalMs]);

  return {
    data: snapshot.data,
    error: snapshot.error?.message ?? null,
    checkedAt: snapshot.revision > 0 ? snapshot.updatedAt : null,
  };
}
