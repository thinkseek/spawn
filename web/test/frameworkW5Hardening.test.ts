// Compatibility entrypoint for docs/ui-blueprint.md; W5 hardening folded into
// ./framework.test.ts and ./runtime.test.ts. Decoder/selection smoke.
import assert from "node:assert/strict";
import { test } from "node:test";
import { decode, decodeFiniteNumber } from "../src/framework/decoders.ts";
import { VirtualLayout, moveSelection } from "../src/framework/virtualList.ts";

test("frameworkW5Hardening entrypoint decoder + selection", () => {
  assert.equal(decode(decodeFiniteNumber, 7), 7);
  const layout = VirtualLayout.fixed(10, 20);
  assert.equal(layout.count, 10);
  assert.equal(moveSelection(9, 1, 10), 9);
});
