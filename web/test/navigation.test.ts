// Navigation entrypoint vocabulary; full navigation contract lives in ./shellUi.test.ts.
import assert from "node:assert/strict";
import { test } from "node:test";
import { ALL_NAV_VIEWS, FIVE_ENTRIES, retiredRoute } from "../src/navigation.ts";

test("navigation entrypoint vocabulary", () => {
  assert.ok(ALL_NAV_VIEWS.length >= 5);
  assert.ok(FIVE_ENTRIES.length >= 1);
  assert.deepEqual(retiredRoute("#/alerts"), { view: "inbox", detail: null });
  assert.equal(retiredRoute("#/fleet"), null);
});
