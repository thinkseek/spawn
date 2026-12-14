// Compatibility entrypoint for docs/ui-blueprint.md; the full polling contract
// lives in ./liveTopics.test.ts and ./framework.test.ts.
import assert from "node:assert/strict";
import { test } from "node:test";
import { LIVE_STRETCH, resolveSseIntervalMs, pollStoreKey } from "../src/storePoll.ts";

test("storePoll entrypoint constants and key/cadence", () => {
  assert.equal(LIVE_STRETCH, 4);
  assert.equal(resolveSseIntervalMs(1000, true, false), 4000);
  assert.match(pollStoreKey("/api/home"), /home/);
});
