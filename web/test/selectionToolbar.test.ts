// The Side Chat selection pill's placement (SelectionToolbar.tsx). node
// strips types by itself but knows no JSX, so the `.tsx` is transpiled by the
// TypeScript web/ already depends on (harness/tsxLoader.ts).

import assert from "node:assert/strict";
import { test } from "node:test";

import "./harness/tsxLoader.ts";

const { selectionPillAt, SelectionToolbar } = await import("../src/components/trace/SelectionToolbar.tsx");

test("the pill sits centred above the selection", () => {
  assert.deepEqual(selectionPillAt({ top: 300, bottom: 320, left: 400, width: 200 }, 1280), { top: 292, left: 500, below: false });
});

test("the pill flips below a selection at the top edge", () => {
  assert.deepEqual(selectionPillAt({ top: 20, bottom: 40, left: 400, width: 100 }, 1280), { top: 48, left: 450, below: true });
});

test("the pill stays on screen at both side edges, even on a narrow phone", () => {
  assert.equal(selectionPillAt({ top: 300, bottom: 320, left: 0, width: 10 }, 1280).left, 120);
  assert.equal(selectionPillAt({ top: 300, bottom: 320, left: 1250, width: 20 }, 1280).left, 1160);
  assert.equal(selectionPillAt({ top: 300, bottom: 320, left: 300, width: 40 }, 200).left, 120);
});

test("the toolbar is a component", () => {
  assert.equal(typeof SelectionToolbar, "function");
});
