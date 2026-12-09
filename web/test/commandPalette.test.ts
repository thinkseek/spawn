import assert from "node:assert/strict";
import { test } from "node:test";

import {
  filterPaletteItems,
  isPaletteShortcut,
  nextActiveIndex,
  type PaletteCategory,
  type PaletteItem,
  type ShortcutEvent,
} from "../src/commandPalette.ts";

function item(title: string, category: PaletteCategory = "view", subtitle?: string, keywords: string[] = []): PaletteItem {
  return { id: `${category}:${title}`, category, title, subtitle, keywords, onSelect: () => undefined };
}

const titles = (items: readonly PaletteItem[]) => items.map((entry) => entry.title);

test("an empty query keeps the given order, up to the limit", () => {
  const items = Array.from({ length: 20 }, (_, index) => item(`Item ${index}`));
  assert.equal(filterPaletteItems(items, "   ").length, 12);
  assert.deepEqual(titles(filterPaletteItems(items, "", 3)), ["Item 0", "Item 1", "Item 2"]);
});

test("a title prefix ranks above a title substring above a keyword or subtitle hit", () => {
  const items = [
    item("Node alpha", "node", "live", ["missions-host"]),
    item("Open missions board", "action"),
    item("Missions", "view"),
  ];
  assert.deepEqual(titles(filterPaletteItems(items, "MISS")), ["Missions", "Open missions board", "Node alpha"]);
});

test("every token must match somewhere, case-insensitively", () => {
  const items = [item("Agent builder", "agent", "worker-7"), item("Agent reviewer", "agent", "worker-9")];
  assert.deepEqual(titles(filterPaletteItems(items, "agent WORKER-9")), ["Agent reviewer"]);
  assert.deepEqual(filterPaletteItems(items, "agent nothing"), []);
});

test("equal ranks keep the given order", () => {
  const items = [item("Cost"), item("Costly mission", "mission"), item("Cost node", "node")];
  assert.deepEqual(titles(filterPaletteItems(items, "cost")), ["Cost", "Costly mission", "Cost node"]);
});

const key = (over: Partial<ShortcutEvent>): ShortcutEvent => ({
  key: "k",
  metaKey: false,
  ctrlKey: false,
  altKey: false,
  shiftKey: false,
  isComposing: false,
  ...over,
});

test("Meta+K opens on a Mac, Ctrl+K elsewhere", () => {
  assert.equal(isPaletteShortcut(key({ metaKey: true }), false, true), true);
  assert.equal(isPaletteShortcut(key({ ctrlKey: true }), false, true), false);
  assert.equal(isPaletteShortcut(key({ ctrlKey: true }), false, false), true);
  assert.equal(isPaletteShortcut(key({ key: "K", ctrlKey: true }), false, false), true);
  assert.equal(isPaletteShortcut(key({ metaKey: true }), false, false), false);
});

test("never with Alt, Shift, an IME composing or another key", () => {
  assert.equal(isPaletteShortcut(key({ ctrlKey: true, altKey: true }), false, false), false);
  assert.equal(isPaletteShortcut(key({ ctrlKey: true, shiftKey: true }), false, false), false);
  assert.equal(isPaletteShortcut(key({ ctrlKey: true, isComposing: true }), false, false), false);
  assert.equal(isPaletteShortcut(key({ key: "j", ctrlKey: true }), false, false), false);
});

test("Ctrl+K inside a terminal stays the shell's kill-to-end-of-line", () => {
  assert.equal(isPaletteShortcut(key({ ctrlKey: true }), true, false), false);
  assert.equal(isPaletteShortcut(key({ metaKey: true }), true, true), true);
});

test("the cursor wraps both ways and rests at 0 on an empty list", () => {
  assert.equal(nextActiveIndex(0, 1, 3), 1);
  assert.equal(nextActiveIndex(2, 1, 3), 0);
  assert.equal(nextActiveIndex(0, -1, 3), 2);
  assert.equal(nextActiveIndex(5, 1, 0), 0);
});
