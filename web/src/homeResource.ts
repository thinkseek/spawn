import { useEffect } from "react";

import { appStore } from "./appStore.ts";
import { useResource } from "./framework/react.ts";
import type { PollResult } from "./storePoll.ts";
import type { LiveSignal, LiveTopic } from "./stream.ts";
import { HOME_URL } from "./homeApi.ts";
import type { Home } from "./homeModel.ts";

export function useHomePoll(intervalMs: number): PollResult<Home> {
  const snapshot = useResource<Home, LiveSignal, LiveTopic>(appStore, HOME_URL);

  useEffect(() => {
    appStore.configureCadence(HOME_URL, { intervalMs, liveIntervalMs: intervalMs * 4 });
  }, [intervalMs]);

  return {
    data: snapshot.data,
    error: snapshot.error?.message ?? null,
    checkedAt: snapshot.revision > 0 ? snapshot.updatedAt : null,
  };
}
