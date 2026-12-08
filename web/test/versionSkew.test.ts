// Version skew and the last self-upgrade (#623): web/src/versionSkew.ts.
import assert from "node:assert/strict";
import { test } from "node:test";

import { normalizeHome } from "../src/homeModel.ts";
import {
  COMMITTED_NOTICE_MS,
  DISMISSED_STORAGE_KEY,
  readDismissed,
  sameBuild,
  skewNoticeKey,
  upgradeImpact,
  upgradeNotice,
  upgradeNoticeKey,
  versionSkew,
  writeDismissed,
  type HomeUpgrade,
  type UpgradeLifecycle,
} from "../src/versionSkew.ts";

const SERVER = "0123456789abcdef0123456789abcdef01234567";
const OLD = "fedcba9876543210fedcba9876543210fedcba98";
const NOW = 1_800_000_000_000;

function upgrade(over: Partial<HomeUpgrade> = {}): HomeUpgrade {
  return { server_build_sha: SERVER, nodes: [], last: null, ...over };
}

test("one build stamped short and full is the same build; non-SHAs are unknown", () => {
  assert.equal(sameBuild(SERVER, SERVER.slice(0, 12)), true);
  assert.equal(sameBuild(SERVER.slice(0, 12), OLD), false);
  assert.equal(sameBuild("", SERVER), null);
  assert.equal(sameBuild("dev-build", SERVER), null);
});

test("client, control plane and nodes on one build are aligned", () => {
  const status = versionSkew(SERVER, upgrade({ nodes: [{ name: "orb", build_sha: SERVER.slice(0, 12) }] }));
  assert.deepEqual(status, { kind: "aligned" });
});

test("a stale bundle and a worker behind are one skew, naming both", () => {
  const status = versionSkew(OLD, upgrade({
    nodes: [
      { name: "edge", build_sha: SERVER },
      { name: "orb", build_sha: OLD.slice(0, 12) },
    ],
  }));
  assert.deepEqual(status, {
    kind: "skewed",
    clientSha: OLD,
    serverSha: SERVER,
    behindNodes: [{ name: "orb", sha: OLD.slice(0, 12) }],
  });
});

test("a node behind with an aligned bundle leaves the client out of the skew", () => {
  const status = versionSkew(SERVER, upgrade({ nodes: [{ name: "orb", build_sha: OLD }] }));
  assert.equal(status.kind, "skewed");
  if (status.kind === "skewed") assert.equal(status.clientSha, "");
});

test("an unknown server build, an older server or a dev bundle is never a skew", () => {
  assert.deepEqual(versionSkew(OLD, upgrade({ server_build_sha: null })), { kind: "aligned" });
  assert.deepEqual(versionSkew(OLD, null), { kind: "aligned" });
  assert.deepEqual(versionSkew("", upgrade()), { kind: "aligned" });
});

const committed: UpgradeLifecycle = { kind: "committed", update_id: "upd-1", version: "v2", at_ms: NOW - 60_000 };
const rolledBack: UpgradeLifecycle = {
  kind: "rolled_back",
  update_id: "upd-1",
  restored_version: "v1",
  failed_version: "v2",
  reason: "health probe failed: serve 503",
  at_ms: NOW - 60_000,
};

test("update_id tells a committed upgrade from a rolled-back one", () => {
  assert.equal(upgradeNotice(committed, NOW, new Set())?.kind, "committed");
  assert.equal(upgradeNotice(rolledBack, NOW, new Set())?.kind, "rolled_back");
  assert.notEqual(upgradeNoticeKey(committed), upgradeNoticeKey(rolledBack));
});

test("a commit is news for a day; a rollback stays until closed", () => {
  const old = NOW + COMMITTED_NOTICE_MS + 1;
  assert.equal(upgradeNotice(committed, old, new Set()), null);
  assert.equal(upgradeNotice(rolledBack, old, new Set())?.kind, "rolled_back");
  assert.equal(upgradeNotice(rolledBack, NOW, new Set([upgradeNoticeKey(rolledBack)])), null);
  assert.equal(upgradeNotice(null, NOW, new Set()), null);
});

test("closing a pending notice never hides the same update's outcome", () => {
  const pending: UpgradeLifecycle = { kind: "pending", update_id: "upd-1", from_version: "v1", to_version: "v2" };
  const dismissed = new Set([upgradeNoticeKey(pending)]);
  assert.equal(upgradeNotice(pending, NOW, dismissed), null);
  assert.equal(upgradeNotice(rolledBack, NOW, dismissed)?.kind, "rolled_back");
});

test("each skew event has its own key", () => {
  const first = versionSkew(OLD, upgrade());
  const second = versionSkew(OLD, upgrade({ nodes: [{ name: "orb", build_sha: OLD }] }));
  assert.ok(first.kind === "skewed" && second.kind === "skewed");
  if (first.kind === "skewed" && second.kind === "skewed") assert.notEqual(skewNoticeKey(first), skewNoticeKey(second));
});

test("closed notices persist, newest kept, and a broken store reads as none", () => {
  const map = new Map<string, string>();
  const store = { getItem: (key: string) => map.get(key) ?? null, setItem: (key: string, value: string) => void map.set(key, value) };
  for (let index = 0; index < 40; index += 1) writeDismissed(store, `k${index}`);
  const kept = readDismissed(store);
  assert.equal(kept.size, 32);
  assert.ok(kept.has("k39") && !kept.has("k0"));
  map.set(DISMISSED_STORAGE_KEY, "{not json");
  assert.equal(readDismissed(store).size, 0);
  assert.equal(readDismissed(null).size, 0);
});

test("the impact of an upgrade under way is the running work and the nodes", () => {
  const impact = upgradeImpact({
    agents: { running: 3, idle: 0, waiting_human: 0, unreachable: 0, total: 3, items: [] },
    missions: {
      tasks: { total: 9, completed: 2, in_flight: 4, blocked: 0, landed_today: 0, completion_pct: null },
    } as never,
    cluster: { topology: { kind: "single_host" }, nodes: [{ name: "control-plane", kind: "control_plane", state: "live", last_seen_ms: NOW }] },
  });
  assert.deepEqual(impact, { runningAgents: 3, inFlightTasks: 4, nodes: ["control-plane"] });
});

test("the strict reader takes the upgrade part and refuses an unknown lifecycle", async () => {
  const { readFileSync } = await import("node:fs");
  const { upgrade: _served, ...fixture } = JSON.parse(
    readFileSync(new URL("./fixtures/home-answer.json", import.meta.url), "utf8"),
  ) as Record<string, unknown>;
  assert.equal(normalizeHome(fixture).upgrade, null, "a server older than #623 says no upgrade");
  const withUpgrade = { ...fixture, upgrade: { server_build_sha: SERVER, nodes: [], last: rolledBack } };
  assert.deepEqual(normalizeHome(withUpgrade).upgrade?.last, rolledBack);
  assert.throws(
    () => normalizeHome({ ...fixture, upgrade: { server_build_sha: null, nodes: [], last: { kind: "exploded", update_id: "x" } } }),
    /upgrade\.last\.kind/,
  );
});
