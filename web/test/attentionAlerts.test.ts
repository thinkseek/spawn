import assert from "node:assert/strict";
import { test } from "node:test";

import {
  desktopAlertsOptedIn,
  diffUnseenAlerts,
  formatTabTitle,
  isWindowAttended,
  toggleDesktopAlerts,
} from "../src/attentionAlerts.ts";

test("the tab title carries the act count only while something waits", () => {
  assert.equal(formatTabTitle("Spawn", 3), "(3) Spawn");
  assert.equal(formatTabTitle("Spawn", 0), "Spawn");
  assert.equal(formatTabTitle("Spawn", -1), "Spawn");
});

test("the window is attended only when shown and focused", () => {
  const doc = (visibilityState: DocumentVisibilityState, focused: boolean) => ({
    visibilityState,
    hasFocus: () => focused,
  });
  assert.equal(isWindowAttended(doc("visible", true)), true);
  assert.equal(isWindowAttended(doc("visible", false)), false);
  assert.equal(isWindowAttended(doc("hidden", true)), false);
});

test("only new, unmuted items are unseen, in their order", () => {
  const items = [{ key: "a" }, { key: "b" }, { key: "c" }, { key: "d" }];
  const fresh = diffUnseenAlerts(items, new Set(["a"]), new Set(["c"]));
  assert.deepEqual(fresh.map((item) => item.key), ["b", "d"]);
});

test("a first reading seeded as seen yields nothing to alert", () => {
  const items = [{ key: "a" }, { key: "b" }];
  const seen = new Set(items.map((item) => item.key));
  assert.deepEqual(diffUnseenAlerts(items, seen, new Set()), []);
  assert.deepEqual(diffUnseenAlerts([...items, { key: "c" }], seen, new Set()).map((item) => item.key), ["c"]);
});

test("alerts start off; permission is asked only when the owner turns them on", async () => {
  let asked = 0;
  const fake = { permission: "default", requestPermission: async () => ((asked += 1), "granted") };
  (globalThis as { Notification?: unknown }).Notification = fake;
  try {
    assert.equal(desktopAlertsOptedIn(), false);
    assert.equal(asked, 0);
    await toggleDesktopAlerts();
    assert.equal(desktopAlertsOptedIn(), true);
    assert.equal(asked, 1);
    await toggleDesktopAlerts();
    assert.equal(desktopAlertsOptedIn(), false);
    assert.equal(asked, 1);
  } finally {
    delete (globalThis as { Notification?: unknown }).Notification;
  }
});
