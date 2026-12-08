import assert from "node:assert/strict";
import { test } from "node:test";

import {
  browserStorage,
  readStoredJson,
  readStoredText,
  writeStoredJson,
  writeStoredText,
  type KeyValueStore,
} from "../src/browserStorage.ts";

function memoryStore(): KeyValueStore & { map: Map<string, string> } {
  const map = new Map<string, string>();
  return {
    map,
    getItem: (key) => map.get(key) ?? null,
    setItem: (key, value) => void map.set(key, value),
  };
}

const throwing: KeyValueStore = {
  getItem: () => {
    throw new Error("blocked");
  },
  setItem: () => {
    throw new Error("quota");
  },
};

test("no window means no browser storage", () => {
  assert.equal(browserStorage(), null);
});

test("text and JSON round-trip through a store", () => {
  const store = memoryStore();
  assert.equal(writeStoredText(store, "a", "x"), true);
  assert.equal(readStoredText(store, "a"), "x");
  assert.equal(writeStoredJson(store, "b", [1, { two: 2 }]), true);
  assert.deepEqual(readStoredJson(store, "b"), [1, { two: 2 }]);
});

test("absent, unparsable or unreadable values read as the fallback", () => {
  const store = memoryStore();
  assert.equal(readStoredText(store, "missing"), null);
  assert.deepEqual(readStoredJson(store, "missing", []), []);
  store.map.set("bad", "{not json");
  assert.equal(readStoredJson(store, "bad"), null);
  assert.deepEqual(readStoredJson(store, "bad", []), []);
  assert.equal(readStoredText(throwing, "a"), null);
  assert.deepEqual(readStoredJson(throwing, "a", []), []);
  assert.deepEqual(readStoredJson(null, "a", []), []);
});

test("a refused or missing store never throws on write", () => {
  assert.equal(writeStoredText(throwing, "a", "x"), false);
  assert.equal(writeStoredJson(throwing, "a", [1]), false);
  assert.equal(writeStoredText(null, "a", "x"), false);
  const cyclic: Record<string, unknown> = {};
  cyclic.self = cyclic;
  const store = memoryStore();
  assert.equal(writeStoredJson(store, "c", cyclic), false);
  assert.equal(store.map.has("c"), false);
});
