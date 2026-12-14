// Compatibility entrypoint for docs/ui-blueprint.md; cadence contract folded
// into ./liveTopics.test.ts.
import assert from "node:assert/strict";
import { test } from "node:test";
import { resolveSseIntervalMs, nextCheckedAt } from "../src/storePoll.ts";

test("pollCadence entrypoint stretches live intervals and throttles checkedAt", () => {
  assert.equal(resolveSseIntervalMs(2000, true, false), 8000);
  assert.equal(resolveSseIntervalMs(2000, false, false), 2000);
  const d = { checked: true, updatedAt: 1000, lastUpdatedAt: null, dataChanged: false, lastCheckedAt: null };
  assert.equal(nextCheckedAt(d), 1000);
});
