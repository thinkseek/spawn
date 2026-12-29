// Compatibility entrypoint for docs/ui-blueprint.md; the full polling contract
// lives in ./liveTopics.test.ts and ./framework.test.ts.
import assert from "node:assert/strict";
import { test } from "node:test";
import { LIVE_STRETCH, resolveSseIntervalMs, pollStoreKey } from "../src/storePoll.ts";

test("storePoll entrypoint constants and key/cadence", () => {
  assert.equal(LIVE_STRETCH, 4);
  assert.equal(resolveSseIntervalMs(1000, true, false), 4000);
  assert.match(pollStoreKey("/api/home"), /home/);
});

test("useStorePoll keeps subscription and registration stable across inline load re-renders", async (t) => {
  const { installMiniDom, MiniElement, miniSettle } = await import("./harness/miniDom.ts");
  const win = installMiniDom();
  Object.defineProperty(globalThis, "HTMLElement", { value: MiniElement, configurable: true, writable: true });
  const { createElement: h } = await import("react");
  const { createRoot } = await import("react-dom/client");
  const { appStore } = await import("../src/appStore.ts");
  const { useStorePoll } = await import("../src/storePoll.ts");

  const key = "test:storePoll:stable";
  const storeKey = pollStoreKey(key);
  let subscribeCount = 0;
  let unsubscribeCount = 0;
  let registerCount = 0;
  const origSubscribe = appStore.subscribe.bind(appStore);
  const origRegister = appStore.register.bind(appStore);

  appStore.subscribe = ((listener: () => void, url?: string) => {
    const unsub = origSubscribe(listener, url);
    if (url !== storeKey) return unsub;
    subscribeCount += 1;
    let released = false;
    return () => {
      if (!released) {
        released = true;
        unsubscribeCount += 1;
      }
      unsub();
    };
  }) as typeof appStore.subscribe;

  appStore.register = ((spec: Parameters<typeof origRegister>[0]) => {
    const specKey = "load" in spec && typeof spec.load === "function" ? spec.key : spec.url;
    if (specKey === storeKey) registerCount += 1;
    return origRegister(spec);
  }) as typeof appStore.register;

  const container = win.document.body.appendChild(win.document.createElement("div"));
  const root = createRoot(container as never);
  t.after(() => {
    root.unmount();
    appStore.subscribe = origSubscribe;
    appStore.register = origRegister;
  });

  const invoked: string[] = [];
  function Probe(props: { tag: string; intervalMs: number }) {
    const res = useStorePoll<string>(
      key,
      async () => {
        invoked.push(props.tag);
        return props.tag;
      },
      props.intervalMs,
      { live: ["nodes"] },
    );
    return h("div", null, res.data ?? "");
  }

  root.render(h(Probe, { tag: "render-1", intervalMs: 60_000 }));
  await miniSettle();
  assert.equal(subscribeCount, 1);
  assert.equal(unsubscribeCount, 0);
  assert.equal(registerCount, 1);

  for (const tag of ["render-2", "render-3", "render-4"]) {
    root.render(h(Probe, { tag, intervalMs: 60_000 }));
    await miniSettle();
  }
  assert.equal(subscribeCount, 1, "fresh inline load closures must not resubscribe");
  assert.equal(unsubscribeCount, 0, "fresh inline load closures must not unsubscribe");
  assert.equal(registerCount, 1, "fresh inline load closures must not re-register");

  const refreshed = await appStore.refresh<string>(storeKey, { fresh: true });
  assert.equal(refreshed, "render-4", "holder ref-sync must invoke the latest load closure");
  assert.equal(invoked.at(-1), "render-4");

  root.render(h(Probe, { tag: "render-5", intervalMs: 30_000 }));
  await miniSettle();
  assert.equal(subscribeCount, 1, "cadence update must not resubscribe");
  assert.equal(unsubscribeCount, 0, "cadence update must not unsubscribe");
  assert.equal(registerCount, 2, "cadence change must re-register updated interval");

  root.unmount();
  await miniSettle();
  assert.equal(unsubscribeCount, 1);
});
