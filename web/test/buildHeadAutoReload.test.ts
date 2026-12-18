// Open tabs pick up a release without a manual tab switch:
// a strict /api/home schema failure and a client-behind-server skew both fetch the new shell.
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";

import "./harness/tsxLoader.ts";

const CLIENT = "a".repeat(40);
const SERVER = "b".repeat(40);
// The build head this test "shell" was baked with; read once at module load by buildHead.ts.
Object.defineProperty(globalThis, "__SPAWN_BUILD_HEAD__", { value: CLIENT, configurable: true });

type UpdateSpy = { updates: number; reloads: number; storage: Map<string, string> };

function spyOnServiceWorker(): UpdateSpy {
  const spy: UpdateSpy = { updates: 0, reloads: 0, storage: new Map() };
  Object.defineProperty(navigator, "serviceWorker", {
    configurable: true,
    value: { getRegistration: async () => ({ update: () => void (spy.updates += 1) }) },
  });
  return spy;
}

function spyOnReload(spy: UpdateSpy): void {
  const storage = {
    getItem: (k: string) => spy.storage.get(k) ?? null,
    setItem: (k: string, v: string) => void spy.storage.set(k, v),
  };
  Object.defineProperty(globalThis, "window", {
    configurable: true,
    writable: true,
    value: { sessionStorage: storage, location: { reload: () => void (spy.reloads += 1) } },
  });
}

const goodHome = () => JSON.parse(readFileSync(new URL("./fixtures/home-answer.json", import.meta.url), "utf8"));

test("a HomeSchemaError asks the service worker for the new shell and reloads once per build head", async () => {
  const { appStore, normalizeHomeForShell } = await import("../src/appStore.ts");
  const { HOME_URL } = await import("../src/homeApi.ts");
  const spy = spyOnServiceWorker();
  spyOnReload(spy);
  // A newer control plane sends an attention kind this shell does not know.
  assert.throws(() => normalizeHomeForShell({ ...goodHome(), agents: { ...goodHome().agents, items: [{ kind: "kind_from_the_future" }] } }), /api\/home/);
  await new Promise((resolve) => setImmediate(resolve));
  assert.equal(spy.updates, 1);
  assert.equal(spy.reloads, 1, "first schema failure reloads the stale shell");
  await new Promise((resolve) => setImmediate(resolve));
  assert.throws(() => normalizeHomeForShell({ ...goodHome(), agents: null }));
  await new Promise((resolve) => setImmediate(resolve));
  assert.equal(spy.updates, 2, "every schema failure keeps asking for the new shell");
  assert.equal(spy.reloads, 1, "the same build head is not reloaded twice");

  const clean = normalizeHomeForShell(goodHome());
  assert.equal(clean.generated_at_ms, goodHome().generated_at_ms);
  assert.ok(appStore.has(HOME_URL), "the HOME resource stays registered");
});

test("skew auto-update key is set only while this page's build is behind the control plane", async () => {
  const { skewAutoUpdateKey } = await import("../src/components/home/UpgradeNotices.tsx");
  const { versionSkew } = await import("../src/versionSkew.ts");
  const behind = versionSkew(CLIENT, { server_build_sha: SERVER, nodes: [], last: null });
  assert.equal(skewAutoUpdateKey(behind), "skew:" + `${CLIENT}:${SERVER}::`);
  const nodesBehind = versionSkew(CLIENT, {
    server_build_sha: CLIENT,
    nodes: [{ name: "n1", build_sha: SERVER, rollout: { state: "behind", tag: "v1" } }],
    last: null,
  });
  assert.equal(nodesBehind.kind, "skewed");
  assert.equal(skewAutoUpdateKey(nodesBehind), null, "node-only skew cannot be fixed by reloading this page");
  assert.equal(skewAutoUpdateKey({ kind: "aligned" }), null);
  assert.equal(skewAutoUpdateKey(versionSkew(CLIENT, null)), null);
});

test("UpgradeNotices asks sw.js for the new shell as soon as the client is behind, once per skew", async (t) => {
  const { installMiniDom, miniSettle, MiniElement } = await import("./harness/miniDom.ts");
  const win = installMiniDom();
  Object.assign(win, { matchMedia: () => ({ matches: false, addEventListener() {}, removeEventListener() {} }) });
  const spy = spyOnServiceWorker();
  const { createElement } = await import("react");
  const { createRoot } = await import("react-dom/client");
  const { UpgradeNotices, skewAutoUpdateKey } = await import("../src/components/home/UpgradeNotices.tsx");
  const { versionSkew, writeDismissed } = await import("../src/versionSkew.ts");
  (await import("../src/i18n.ts")).setLocale("en");
  const mount = () => {
    const container: MiniElement = win.document.body.appendChild(win.document.createElement("div"));
    const root = createRoot(container as never);
    t.after(() => root.unmount());
    return { container, root };
  };
  const { container, root } = mount();
  const home = (server_build_sha: string | null) => ({
    ...goodHome(),
    upgrade: { server_build_sha, nodes: [], last: null },
  });
  const hasNotice = (root: MiniElement) => root.findAll((el) => el.getAttribute("data-testid") === "version-skew-notice").length === 1;
  const show = async (h: ReturnType<typeof home>) => {
    root.render(createElement(UpgradeNotices, { home: h }));
    await miniSettle();
  };

  await show(home(null));
  assert.equal(spy.updates, 0, "aligned: nothing to fetch");
  await show(home(CLIENT));
  assert.equal(spy.updates, 0);
  await show(home(SERVER));
  assert.ok(hasNotice(container), "the skew notice is rendered");
  assert.equal(spy.updates, 1, "client behind: the update is requested without a tab switch");
  await show(home(SERVER));
  assert.equal(spy.updates, 1, "a re-render with the same skew does not ask again");
  await show(home(null));
  assert.equal(spy.updates, 1, "aligned again: no request");

  // A dismissed banner must not pin the tab to the stale shell.
  writeDismissed(win.localStorage, skewAutoUpdateKey(versionSkew(CLIENT, home(SERVER).upgrade)) ?? "");
  root.unmount();
  const reopened = mount();
  reopened.root.render(createElement(UpgradeNotices, { home: home(SERVER) }));
  await miniSettle();
  assert.equal(hasNotice(reopened.container), false, "the dismissed banner stays hidden");
  assert.equal(spy.updates, 2, "the hidden banner still fetches the new shell");
});
