import assert from "node:assert/strict";
import { test } from "node:test";

import {
  CHUNK_RELOAD_KEY,
  installChunkReloadGuard,
  reloadForStaleChunk,
  reloadOnceForChunkLoadError,
  resolveBuildReloadKey,
  runSpeculativePreload,
  type ReloadStorage,
} from "../src/chunkReloadGuard.ts";

function memoryStorage(): ReloadStorage & { data: Map<string, string> } {
  const data = new Map<string, string>();
  return {
    data,
    getItem: (key) => data.get(key) ?? null,
    setItem: (key, value) => void data.set(key, value),
  };
}

test("a stale chunk reloads once per build, never in a loop", () => {
  const storage = memoryStorage();
  let reloads = 0;
  const reload = (): void => void (reloads += 1);
  assert.equal(reloadOnceForChunkLoadError("abc", storage, reload), true, "first hit reloads");
  assert.equal(storage.data.get(CHUNK_RELOAD_KEY), "abc");
  assert.equal(reloadOnceForChunkLoadError("abc", storage, reload), false, "same build: the error card");
  assert.equal(reloadOnceForChunkLoadError("def", storage, reload), true, "a new build reloads again");
  assert.equal(reloads, 2);
});

test("a missing or throwing store never reloads", () => {
  let reloads = 0;
  const reload = (): void => void (reloads += 1);
  const throwing: ReloadStorage = {
    getItem: () => {
      throw new Error("SecurityError");
    },
    setItem: () => {},
  };
  const full: ReloadStorage = {
    getItem: () => null,
    setItem: () => {
      throw new Error("QuotaExceededError");
    },
  };
  assert.equal(reloadOnceForChunkLoadError("abc", null, reload), false);
  assert.equal(reloadOnceForChunkLoadError("abc", throwing, reload), false);
  assert.equal(reloadOnceForChunkLoadError("abc", full, reload), false);
  assert.equal(reloads, 0);
});

test("vite:preloadError reloads for the page, never for a speculative prefetch", async () => {
  const storage = memoryStorage();
  let reloads = 0;
  const captured: { handler?: (event: { preventDefault(): void }) => void } = {};
  const previous = Reflect.get(globalThis, "window");
  Reflect.set(globalThis, "window", {
    sessionStorage: storage,
    location: { reload: () => void (reloads += 1) },
    addEventListener: (_type: string, listener: typeof captured.handler) => {
      captured.handler = listener;
    },
  });
  try {
    installChunkReloadGuard();
    let prevented = 0;
    const event = { preventDefault: () => void (prevented += 1) };
    let release = (): void => {};
    const warmUp = runSpeculativePreload(() => new Promise<void>((resolve) => (release = resolve)));
    captured.handler?.(event);
    assert.equal(reloads, 0, "a warm-up's failure never takes the page away");
    assert.equal(prevented, 0, "a warm-up's error still reaches an overlapping route load");
    release();
    await warmUp;
    captured.handler?.(event);
    assert.equal(reloads, 1, "the page's own failure reloads");
    captured.handler?.(event);
    assert.equal(reloads, 1, "once per build");
    assert.equal(prevented, 1, "only the reload suppresses Vite's rethrow");
  } finally {
    Reflect.set(globalThis, "window", previous);
  }
});

test("a rejected warm-up leaves the speculative window and rethrows to its caller", async () => {
  const chunkError = new Error("Failed to fetch dynamically imported module");
  await assert.rejects(
    runSpeculativePreload(() => Promise.reject(chunkError)),
    chunkError,
  );
  let ran = false;
  await runSpeculativePreload(async () => void (ran = true));
  assert.equal(ran, true);
});

test("empty CLIENT_BUILD_HEAD falls back to entry script src across deploys", () => {
  const storage = memoryStorage();
  let reloads = 0;
  let entrySrc = "/assets/index-AAA.js";
  const prevWindow = Reflect.get(globalThis, "window");
  const prevDocument = Reflect.get(globalThis, "document");
  Reflect.set(globalThis, "window", {
    sessionStorage: storage,
    location: { reload: () => void (reloads += 1) },
  });
  Reflect.set(globalThis, "document", {
    querySelector: (selector: string) =>
      selector === 'script[type="module"][src]' ? { getAttribute: (name: string) => (name === "src" ? entrySrc : null) } : null,
  });
  try {
    assert.equal(reloadForStaleChunk(), true, "first failure on deploy A reloads");
    assert.equal(storage.data.get(CHUNK_RELOAD_KEY), "/assets/index-AAA.js");
    assert.equal(reloadForStaleChunk(), false, "second failure on deploy A does not loop");
    assert.equal(reloads, 1);

    entrySrc = "/assets/index-BBB.js";
    assert.equal(reloadForStaleChunk(), true, "next deploy in same tab reloads once");
    assert.equal(storage.data.get(CHUNK_RELOAD_KEY), "/assets/index-BBB.js");
    assert.equal(reloadForStaleChunk(), false, "second failure on deploy B does not loop");
    assert.equal(reloads, 2);
  } finally {
    Reflect.set(globalThis, "window", prevWindow);
    Reflect.set(globalThis, "document", prevDocument);
  }
});

test("resolveBuildReloadKey prefers non-empty buildHead and degrades safely without DOM", () => {
  const prevDocument = Reflect.get(globalThis, "document");
  try {
    Reflect.set(globalThis, "document", {
      querySelector: () => ({ getAttribute: () => "/assets/index-AAA.js" }),
    });
    assert.equal(resolveBuildReloadKey("deadbeef", "/assets/index-AAA.js"), "deadbeef");
    assert.equal(resolveBuildReloadKey("  deadbeef  "), "deadbeef");
    assert.equal(resolveBuildReloadKey("", "  /assets/index-BBB.js  "), "/assets/index-BBB.js");
    assert.equal(resolveBuildReloadKey("   "), "/assets/index-AAA.js");

    Reflect.set(globalThis, "document", undefined);
    assert.equal(resolveBuildReloadKey(""), "");

    Reflect.set(globalThis, "document", {
      querySelector: () => {
        throw new Error("SecurityError");
      },
    });
    assert.equal(resolveBuildReloadKey(""), "");
  } finally {
    Reflect.set(globalThis, "document", prevDocument);
  }
});
