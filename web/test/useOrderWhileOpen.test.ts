// The palette's order lock: rows already shown hold their place while the
// list is open; live arrivals append, departures drop out.
//
// Run: `node --test web/test/useOrderWhileOpen.test.ts` (Node 22 type
// stripping).

import assert from "node:assert/strict";
import { test } from "node:test";

import { keepOrder } from "../src/hooks/useOrderWhileOpen.ts";

const id = (row: { id: string }) => row.id;
const rows = (...ids: string[]) => ids.map((value) => ({ id: value }));

test("a live reorder keeps the locked order", () => {
  assert.deepEqual(keepOrder(rows("c", "a", "b"), id, ["a", "b", "c"]).map(id), ["a", "b", "c"]);
});

test("new rows append at the end in their own order; gone rows drop out", () => {
  assert.deepEqual(keepOrder(rows("x", "b", "y", "a"), id, ["a", "b", "c"]).map(id), ["a", "b", "x", "y"]);
});

test("an empty lock leaves the order as it came", () => {
  assert.deepEqual(keepOrder(rows("b", "a"), id, []).map(id), ["b", "a"]);
});
