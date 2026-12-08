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

const SERVER = "f9bf03006b58a5f9b4297669fd3aceafd63043b3";
const OLD = "fedcba9876543210fedcba9876543210fedcba98";
const NODE_SHA = "6b698b0be8390123456789abcdef0123456789ab";
const NODE_OLD_SHA = "11223344556677889900aabbccddeeff00112233";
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

test("cross-repo live fleet (spawn vs spawn-node v0.1.21) is aligned with current rollout, null rollout, or omitted rollout", () => {
  const client = SERVER.slice(0, 12);
  const workerNames = ["desktop", "laptop", "nas", "pi", "workstation"];
  const withCurrent = workerNames.map((name) => ({
    name,
    build_sha: NODE_SHA,
    node_version: "0.1.21",
    rollout: { state: "current" as const, tag: "v0.1.21" },
  }));
  assert.deepEqual(versionSkew(client, upgrade({ server_build_sha: client, nodes: withCurrent })), { kind: "aligned" });

  const withNullRollout = workerNames.map((name) => ({
    name,
    build_sha: NODE_SHA,
    node_version: "0.1.21",
    rollout: null,
  }));
  assert.deepEqual(versionSkew(client, upgrade({ server_build_sha: client, nodes: withNullRollout })), { kind: "aligned" });

  const withOmittedRollout = workerNames.map((name) => ({
    name,
    build_sha: NODE_SHA,
  }));
  assert.deepEqual(versionSkew(client, upgrade({ server_build_sha: client, nodes: withOmittedRollout })), { kind: "aligned" });
});

test("behind and rolled_back rollout states skew while current and upgrading stay aligned", () => {
  assert.deepEqual(
    versionSkew(
      SERVER,
      upgrade({
        nodes: [
          { name: "desktop", build_sha: NODE_SHA, node_version: "0.1.22", rollout: { state: "current", tag: "v0.1.22" } },
          { name: "edge", build_sha: NODE_OLD_SHA, node_version: "0.1.21", rollout: { state: "upgrading", tag: "v0.1.22" } },
          { name: "orb", build_sha: NODE_OLD_SHA, node_version: "0.1.20", rollout: { state: "upgrading", tag: null } },
        ],
      }),
    ),
    { kind: "aligned" },
  );

  const status = versionSkew(
    SERVER,
    upgrade({
      nodes: [
        { name: "desktop", build_sha: NODE_SHA, node_version: "0.1.22", rollout: { state: "current", tag: "v0.1.22" } },
        { name: "edge", build_sha: NODE_OLD_SHA, node_version: "0.1.21", rollout: { state: "behind", tag: "v0.1.22" } },
        { name: "orb", build_sha: NODE_OLD_SHA.slice(0, 12), node_version: "0.1.20", rollout: { state: "rolled_back", tag: "v0.1.22" } },
      ],
    }),
  );
  assert.deepEqual(status, {
    kind: "skewed",
    clientSha: "",
    serverSha: SERVER,
    behindNodes: [
      { name: "edge", sha: NODE_OLD_SHA, version: "0.1.21", targetTag: "v0.1.22", rolloutState: "behind" },
      { name: "orb", sha: NODE_OLD_SHA.slice(0, 12), version: "0.1.20", targetTag: "v0.1.22", rolloutState: "rolled_back" },
    ],
    divergedNodes: [],
  });
});

test("combined client skew and behind nodes surface both together", () => {
  const status = versionSkew(
    OLD,
    upgrade({
      nodes: [
        { name: "edge", build_sha: NODE_SHA, node_version: "0.1.22", rollout: { state: "current", tag: "v0.1.22" } },
        { name: "orb", build_sha: NODE_OLD_SHA, node_version: "0.1.21", rollout: { state: "behind", tag: "v0.1.22" } },
      ],
    }),
  );
  assert.deepEqual(status, {
    kind: "skewed",
    clientSha: OLD,
    serverSha: SERVER,
    behindNodes: [{ name: "orb", sha: NODE_OLD_SHA, version: "0.1.21", targetTag: "v0.1.22", rolloutState: "behind" }],
    divergedNodes: [],
  });
});

test("without rollout, fleet divergence skews only on distinct hex builds and folds prefix SHAs", () => {
  assert.deepEqual(
    versionSkew(
      SERVER,
      upgrade({
        nodes: [
          { name: "desktop", build_sha: NODE_SHA.slice(0, 8), node_version: "0.1.21" },
          { name: "edge", build_sha: NODE_SHA, node_version: "0.1.21" },
        ],
      }),
    ),
    { kind: "aligned" },
  );

  assert.deepEqual(
    versionSkew(
      SERVER,
      upgrade({
        nodes: [
          { name: "desktop", build_sha: NODE_SHA, node_version: "0.1.21" },
          { name: "legacy", build_sha: "dev-build" },
        ],
      }),
    ),
    { kind: "aligned" },
  );

  const diverged = versionSkew(
    SERVER,
    upgrade({
      nodes: [
        { name: "desktop", build_sha: NODE_SHA, node_version: "0.1.21" },
        { name: "orb", build_sha: NODE_OLD_SHA.slice(0, 12), node_version: "0.1.20" },
        { name: "legacy", build_sha: "dev-build" },
      ],
    }),
  );
  assert.deepEqual(diverged, {
    kind: "skewed",
    clientSha: "",
    serverSha: SERVER,
    behindNodes: [],
    divergedNodes: [
      { name: "desktop", sha: NODE_SHA, version: "0.1.21" },
      { name: "orb", sha: NODE_OLD_SHA.slice(0, 12), version: "0.1.20" },
    ],
  });
});

test("unknown server_build_sha still detects node skew, while null upgrade or dev bundle with aligned nodes is aligned", () => {
  assert.deepEqual(versionSkew(OLD, null), { kind: "aligned" });
  assert.deepEqual(versionSkew("", upgrade({ nodes: [{ name: "desktop", build_sha: NODE_SHA }] })), { kind: "aligned" });
  assert.deepEqual(versionSkew(OLD, upgrade({ server_build_sha: null })), { kind: "aligned" });
  assert.deepEqual(
    versionSkew(
      OLD,
      upgrade({
        server_build_sha: null,
        nodes: [{ name: "orb", build_sha: NODE_OLD_SHA, rollout: { state: "behind", tag: "v0.1.22" } }],
      }),
    ),
    {
      kind: "skewed",
      clientSha: "",
      serverSha: "",
      behindNodes: [{ name: "orb", sha: NODE_OLD_SHA, version: null, targetTag: "v0.1.22", rolloutState: "behind" }],
      divergedNodes: [],
    },
  );
  assert.deepEqual(
    versionSkew(
      "",
      upgrade({
        server_build_sha: null,
        nodes: [
          { name: "desktop", build_sha: NODE_SHA },
          { name: "orb", build_sha: NODE_OLD_SHA },
        ],
      }),
    ),
    {
      kind: "skewed",
      clientSha: "",
      serverSha: "",
      behindNodes: [],
      divergedNodes: [
        { name: "desktop", sha: NODE_SHA, version: null },
        { name: "orb", sha: NODE_OLD_SHA, version: null },
      ],
    },
  );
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
  const clientOnly = versionSkew(OLD, upgrade());
  const behind = versionSkew(OLD, upgrade({ nodes: [{ name: "orb", build_sha: NODE_OLD_SHA, rollout: { state: "behind", tag: "v0.1.21" } }] }));
  const rolledBackEvent = versionSkew(OLD, upgrade({ nodes: [{ name: "orb", build_sha: NODE_OLD_SHA, rollout: { state: "rolled_back", tag: "v0.1.21" } }] }));
  const nextRelease = versionSkew(OLD, upgrade({ nodes: [{ name: "orb", build_sha: NODE_OLD_SHA, rollout: { state: "behind", tag: "v0.1.22" } }] }));
  const diverged = versionSkew(OLD, upgrade({
    nodes: [
      { name: "desktop", build_sha: NODE_SHA },
      { name: "orb", build_sha: NODE_OLD_SHA },
    ],
  }));
  const events = [clientOnly, behind, rolledBackEvent, nextRelease, diverged];
  assert.ok(events.every((event) => event.kind === "skewed"));
  const keys = events.map((event) => skewNoticeKey(event as Extract<typeof event, { kind: "skewed" }>));
  assert.equal(new Set(keys).size, events.length);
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

test("the strict reader parses node_version and rollout variants, handles N-1 omissions, and refuses unknown states", async () => {
  const { readFileSync } = await import("node:fs");
  const { upgrade: _served, ...fixture } = JSON.parse(
    readFileSync(new URL("./fixtures/home-answer.json", import.meta.url), "utf8"),
  ) as Record<string, unknown>;
  assert.equal(normalizeHome(fixture).upgrade, null, "a server older than #623 says no upgrade");

  const nodesInput = [
    { name: "n1", build_sha: NODE_SHA, node_version: "0.1.21", rollout: { state: "current", tag: "v0.1.21" } },
    { name: "n2", build_sha: NODE_OLD_SHA, rollout: { state: "upgrading", tag: "v0.1.22" } },
    { name: "n3", build_sha: NODE_OLD_SHA, rollout: { state: "upgrading", tag: null } },
    { name: "n4", build_sha: NODE_OLD_SHA, node_version: "0.1.20", rollout: { state: "rolled_back", tag: "v0.1.22" } },
    { name: "n5", build_sha: NODE_OLD_SHA, rollout: { state: "behind", tag: "v0.1.22" } },
    { name: "n6-n1", build_sha: NODE_SHA },
  ];
  const withUpgrade = { ...fixture, upgrade: { server_build_sha: SERVER, nodes: nodesInput, last: rolledBack } };
  const parsed = normalizeHome(withUpgrade);
  assert.deepEqual(parsed.upgrade?.last, rolledBack);
  assert.deepEqual(parsed.upgrade?.nodes, [
    { name: "n1", build_sha: NODE_SHA, node_version: "0.1.21", rollout: { state: "current", tag: "v0.1.21" } },
    { name: "n2", build_sha: NODE_OLD_SHA, node_version: null, rollout: { state: "upgrading", tag: "v0.1.22" } },
    { name: "n3", build_sha: NODE_OLD_SHA, node_version: null, rollout: { state: "upgrading", tag: null } },
    { name: "n4", build_sha: NODE_OLD_SHA, node_version: "0.1.20", rollout: { state: "rolled_back", tag: "v0.1.22" } },
    { name: "n5", build_sha: NODE_OLD_SHA, node_version: null, rollout: { state: "behind", tag: "v0.1.22" } },
    { name: "n6-n1", build_sha: NODE_SHA, node_version: null, rollout: null },
  ]);

  assert.throws(
    () => normalizeHome({ ...fixture, upgrade: { server_build_sha: null, nodes: [], last: { kind: "exploded", update_id: "x" } } }),
    /upgrade\.last\.kind/,
  );
  assert.throws(
    () => normalizeHome({
      ...fixture,
      upgrade: { server_build_sha: SERVER, nodes: [{ name: "n1", build_sha: NODE_SHA, rollout: { state: "stalled", tag: "v0.1.21" } }], last: null },
    }),
    /upgrade\.nodes\[0\]\.rollout\.state/,
  );
  assert.throws(
    () => normalizeHome({
      ...fixture,
      upgrade: { server_build_sha: SERVER, nodes: [{ name: "n1", build_sha: NODE_SHA, rollout: { state: "behind" } }], last: null },
    }),
    /upgrade\.nodes\[0\]\.rollout\.tag/,
  );
});
