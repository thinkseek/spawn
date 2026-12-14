// Compatibility entrypoint for docs/ui-blueprint.md; folded lifecycle now
// lives in ./framework.test.ts. Core store contract smoke.
import assert from "node:assert/strict";
import { test } from "node:test";
import { ResourceStore } from "../src/framework/store.ts";

test("frameworkStore entrypoint serves an idle snapshot without a reader", () => {
  const store = new ResourceStore();
  const handle = store.register({ url: "/api/x", normalize: (r: unknown) => r });
  assert.equal(handle.snapshot().status, "idle");
  store.dispose();
});
