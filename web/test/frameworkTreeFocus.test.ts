// Regression tests for the virtual-tree keyboard focus retention fix
// (PR #471 R2, P1-3). The helper is a pure decision over structural node
// shapes, so these tests run under `node --test` with no DOM; a source
// contract test then verifies both wired views actually call it from their
// arrow-navigation branch and keep `role="tree"` + `tabIndex={0}` on the
// persistent container that VirtualViewport renders.

import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { test } from "node:test";

import { isTreeNavKey, retainTreeFocus } from "../src/framework/treeFocus.ts";

class FakeFocusNode {
  readonly parent: FakeFocusNode | null;
  readonly focusCalls: Array<{ preventScroll?: boolean }> = [];

  constructor(parent: FakeFocusNode | null = null) {
    this.parent = parent;
  }

  contains(other: unknown): boolean {
    for (let node = other as FakeFocusNode | null; node !== null; node = node.parent) {
      if (node === this) return true;
    }
    return false;
  }

  focus(options?: { preventScroll?: boolean }): void {
    this.focusCalls.push(options ?? {});
  }
}

test("retainTreeFocus moves focus from a descendant row button to the persistent container", () => {
  const container = new FakeFocusNode();
  const rowButton = new FakeFocusNode(container);

  const moved = retainTreeFocus(container, rowButton);

  assert.equal(moved, true);
  assert.equal(container.focusCalls.length, 1);
  assert.deepEqual(container.focusCalls[0], { preventScroll: true });
});

test("retainTreeFocus is a no-op when focus is already on the container", () => {
  const container = new FakeFocusNode();
  assert.equal(retainTreeFocus(container, container), false);
  assert.equal(container.focusCalls.length, 0);
});

test("retainTreeFocus does not steal focus from an outside element such as body", () => {
  const container = new FakeFocusNode();
  const body = new FakeFocusNode(null);
  assert.equal(retainTreeFocus(container, body), false);
  assert.equal(container.focusCalls.length, 0);
});

test("retainTreeFocus tolerates missing container or active element", () => {
  const container = new FakeFocusNode();
  const descendant = new FakeFocusNode(container);
  assert.equal(retainTreeFocus(null, descendant), false);
  assert.equal(retainTreeFocus(undefined, descendant), false);
  assert.equal(retainTreeFocus(container, null), false);
  assert.equal(retainTreeFocus(container, undefined), false);
  assert.equal(container.focusCalls.length, 0);
});

test("retainTreeFocus walks the parent chain through nested descendants", () => {
  const container = new FakeFocusNode();
  const labelWrap = new FakeFocusNode(container);
  const row = new FakeFocusNode(labelWrap);
  const button = new FakeFocusNode(row);
  assert.equal(retainTreeFocus(container, button), true);
  assert.equal(container.focusCalls.length, 1);
  assert.deepEqual(container.focusCalls[0], { preventScroll: true });
});

test("isTreeNavKey covers the row-navigation key family only", () => {
  for (const key of ["ArrowUp", "ArrowDown", "Home", "End", "PageUp", "PageDown"]) {
    assert.equal(isTreeNavKey(key), true, `${key} is a nav key`);
  }
  for (const key of ["ArrowLeft", "ArrowRight", "Enter", "Escape", "Tab", " ", "a"]) {
    assert.equal(isTreeNavKey(key), false, `${key} is not a row-move nav key`);
  }
});

test("TraceView and MissionTimeline wire focus retention into arrow navigation and keep the tree contract", () => {
  const traceUrl = new URL("../src/components/trace/TraceView.tsx", import.meta.url);
  const missionsUrl = new URL("../src/components/missions/MissionTimeline.tsx", import.meta.url);
  const viewportUrl = new URL("../src/framework/VirtualViewport.tsx", import.meta.url);
  const trace = readFileSync(traceUrl, "utf8");
  const missions = readFileSync(missionsUrl, "utf8");
  const viewport = readFileSync(viewportUrl, "utf8");

  for (const [name, source] of [
    ["TraceView", trace],
    ["MissionTimeline", missions],
  ] as const) {
    assert.match(
      source,
      /import \{ retainTreeFocus \} from "\.\.\/\.\.\/framework\/treeFocus\.ts";/,
      `${name} imports the shared focus helper`,
    );
    assert.match(
      source,
      /retainTreeFocus\(event\.currentTarget, document\.activeElement\)/,
      `${name} transfers focus on arrow navigation`,
    );
    // The call must sit inside the ArrowUp/ArrowDown branch (before the
    // selection update), not in an unrelated handler.
    const arrowBranch = source.slice(source.indexOf('case "ArrowDown"'));
    assert.ok(arrowBranch.includes("retainTreeFocus"), `${name}: retention is in the arrow branch`);
    assert.match(source, /role: "tree"/, `${name} keeps role="tree"`);
    assert.match(source, /tabIndex: 0/, `${name} keeps the persistent tree container focusable`);
    assert.match(source, /onKeyDown,/, `${name} keeps the key handler wired`);
  }

  // VirtualViewport spreads the caller's contentProps (role/tabIndex/
  // onKeyDown) onto the persistent full-height content element; only the
  // row children are windowed and unmounted.
  assert.match(viewport, /\{\.\.\.restContentProps\}/);
  assert.match(viewport, /ref=\{mergeRefs<HTMLDivElement>\(contentRef\)\}/);
});
