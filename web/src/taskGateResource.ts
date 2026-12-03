// ResourceStore binding for one task's gate detail (Wave 5 Track 5B /
// issue #472): `/api/tasks/<n>/gate` moved off the ad-hoc board poll in
// TaskGate onto the shared `appStore`, keeping the exact same read model
// (`normalizeTaskDetail`), the same fixed cadence (5s while the task is
// active, 10 min once settled) and the same error string the panel renders.
//
// The resource is tagged with the `missions` topic: the endpoint's server
// reader (`serve.rs::rsi_task` -> `PostgresStore::objective_task`,
// `OBJECTIVE_TASK`) reads `mission_tasks` (the `work` domain) and the
// task's `task.gated` control records in `spawn_events` (the `grading`
// domain); `topicsOf` routes both to `missions` (and grading also to
// `approvals`). A gate verdict or mission/task change therefore wakes an
// immediate re-read while the section is open, in addition to the backstop.

import { useEffect } from "react";

import { appStore } from "./appStore.ts";
import { useResource } from "./framework/react.ts";
import type { PollResult } from "./storePoll.ts";
import { normalizeTaskDetail, type RsiTaskDetail } from "./rsi.ts";
import type { LiveSignal, LiveTopic } from "./stream.ts";

/** The exact endpoint URL the original `fetchTask(task, signal)` read. */
export function taskGateUrl(task: number | string): string {
  return `/api/tasks/${encodeURIComponent(String(task))}/gate`;
}

/** Active-task backstop cadence (matches TaskGate's original poll interval). */
export const TASK_GATE_ACTIVE_INTERVAL_MS = 5_000;
/** Settled tasks never change again; the old poll slowed to 10 minutes. */
export const TASK_GATE_SETTLED_INTERVAL_MS = 600_000;

/**
 * Subscribe to one task's gate detail through [`appStore`].
 *
 * Registration is idempotent per URL (the store keeps the first definition);
 * it happens during render so `useResource`'s external snapshot exists on the
 * first render. Cadence is refined in an effect because the settled flag can
 * flip while the section stays mounted.
 */
export function useTaskGateDetail(
  task: number | string,
  settled: boolean,
): PollResult<RsiTaskDetail> {
  const url = taskGateUrl(task);

  // Render-phase registration/live update for this per-task URL. The
  // options refresh on every render; cadence changes are applied by the
  // store's update path (and the effect below) and re-arm an armed timer
  // promptly.
  appStore.register<RsiTaskDetail>({
    url,
    normalize: normalizeTaskDetail,
    topics: ["missions"],
    intervalMs: settled ? TASK_GATE_SETTLED_INTERVAL_MS : TASK_GATE_ACTIVE_INTERVAL_MS,
    // The old TaskGate poll carried no live list and never stretched; keep
    // the fixed backstop even with a healthy SSE. Topic invalidation adds
    // the immediate wake without changing the timer cadence.
    liveIntervalMs: settled ? TASK_GATE_SETTLED_INTERVAL_MS : TASK_GATE_ACTIVE_INTERVAL_MS,
  });

  const snapshot = useResource<RsiTaskDetail, LiveSignal, LiveTopic>(appStore, url);

  useEffect(() => {
    appStore.configureCadence(url, {
      intervalMs: settled ? TASK_GATE_SETTLED_INTERVAL_MS : TASK_GATE_ACTIVE_INTERVAL_MS,
      liveIntervalMs: settled ? TASK_GATE_SETTLED_INTERVAL_MS : TASK_GATE_ACTIVE_INTERVAL_MS,
    });
  }, [url, settled]);

  return {
    data: snapshot.data,
    error: snapshot.error?.message ?? null,
    checkedAt: snapshot.revision > 0 ? snapshot.updatedAt : null,
  };
}
