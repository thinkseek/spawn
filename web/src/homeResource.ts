// React binding for the Home resource on the shared app store (Wave 5 /
// #472): returns the same `PollResult<Home>` shape the unified
// `useStorePoll` hook produces, so FleetView and the sidebar badge consume
// it unchanged.

import { useEffect } from "react";

import { appStore } from "./appStore.ts";
import { useResource } from "./framework/react.ts";
import type { PollResult } from "./storePoll.ts";
import type { LiveSignal, LiveTopic } from "./stream.ts";
import { HOME_URL } from "./homeApi.ts";
import type { Home } from "./homeModel.ts";

/**
 * Subscribe to `/api/home` through [`appStore`].
 *
 * `intervalMs` is the disconnected/backstop cadence (5s while the Overview
 * is on screen, 15s in every other view, matching the original App poll);
 * the healthy-SSE cadence is the same 4x stretch `resolveSseIntervalMs`
 * applies to every live-topic poll via `LIVE_STRETCH`. Live frames of
 * Home's six topics wake an immediate fresh read through the store bridge.
 *
 * `checkedAt` stays `null` for the sessionStorage-seeded snapshot (revision
 * 0) until the store publishes its first read, preserving FleetView's
 * "hydrated copy counts as fresh, label uses the server generated_at"
 * branch. Afterwards it is the published snapshot's update time (the last
 * successful fold or the last state-changing error fold).
 */
export function useHomePoll(intervalMs: number): PollResult<Home> {
  const snapshot = useResource<Home, LiveSignal, LiveTopic>(appStore, HOME_URL);

  useEffect(() => {
    appStore.configureCadence(HOME_URL, {
      intervalMs,
      liveIntervalMs: intervalMs * 4,
    });
  }, [intervalMs]);

  return {
    data: snapshot.data,
    error: snapshot.error?.message ?? null,
    checkedAt: snapshot.revision > 0 ? snapshot.updatedAt : null,
  };
}
