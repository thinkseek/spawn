import assert from "node:assert/strict";
import { test } from "node:test";

import {
  buildShaBadge,
  coresText,
  cpuLimit,
  mergeNodeRows,
  nodeVersionText,
  normalizeNodeList,
  normalizeNodes,
  powerOf,
  powerText,
  powerTone,
  reachText,
  rolloutOf,
  rolloutText,
  rolloutTone,
  shortBuildSha,
  viaText,
} from "../src/nodes.ts";

const GIB = 1024 ** 3;

/** `/api/nodes` as the server answers it (serve.rs `nodes`, crate
 * spawn-postgres nodes.rs `NODES`): no clock, no ssh destination. */
const ANSWER = {
  nodes: [
    {
      name: "runner",
      state: "lost",
      lost_since_ms: 900_000,
      arch: "aarch64",
      cores: 10,
      cpu_max: "600000 100000",
      mem_total: 18 * GIB,
      mem_max: 12 * GIB,
      disk_free: 205 * GIB,
      gpu: null,
      heartbeat: { at_ms: 800_000, load1: 7.6, mem_available: 7 * GIB, disk_free: 200 * GIB },
    },
    {
      name: "desktop",
      state: "live",
      lost_since_ms: null,
      arch: "x86_64",
      cores: 16,
      cpu_max: "max 100000",
      mem_total: 31 * GIB,
      mem_max: null,
      disk_free: 74 * GIB,
      gpu: [{ name: "NVIDIA GeForce RTX 4070 Ti SUPER", memory_mb: 16_376 }],
      heartbeat: null,
    },
    { name: "odd", state: "busy" },
    { state: "live" },
  ],
};

test("the server's nodes become rows by name, each with its state and sample as said", () => {
  assert.deepEqual(normalizeNodes(ANSWER), [
    {
      name: "desktop",
      state: "live",
      arch: "x86_64",
      os: null,
      labels: [],
      cores: 16,
      cpu_limit: null,
      mem_bytes: 31 * GIB,
      mem_available_bytes: null,
      mem_used_bytes: null,
      mem_used_pct: null,
      disk_total_bytes: null,
      disk_free_bytes: 74 * GIB,
      load1: null,
      cpu_pct: null,
      tmpfs_free_mb: null,
      tmpfs_total_mb: null,
      gpu: "RTX 4070 Ti SUPER 16G",
      sampled_ms: null,
      lost_since_ms: null,
      transport: "ssh",
      mode: "direct",
      via: [],
      power: null,
      low_battery_drain: false,
      effective_drained: false,
      schedulable: null,
      build_sha: null,
      node_version: null,
      rollout: null,
    },
    {
      name: "runner",
      state: "lost",
      arch: "aarch64",
      os: null,
      labels: [],
      cores: 10,
      cpu_limit: 6,
      mem_bytes: 12 * GIB,
      mem_available_bytes: 7 * GIB,
      mem_used_bytes: 5 * GIB,
      mem_used_pct: 41.7,
      disk_total_bytes: null,
      disk_free_bytes: 200 * GIB,
      load1: 7.6,
      cpu_pct: 76,
      tmpfs_free_mb: null,
      tmpfs_total_mb: null,
      gpu: null,
      sampled_ms: 800_000,
      lost_since_ms: 900_000,
      transport: "ssh",
      mode: "direct",
      via: [],
      power: null,
      low_battery_drain: false,
      effective_drained: false,
      schedulable: null,
      build_sha: null,
      node_version: null,
      rollout: null,
    },
  ]);
  assert.deepEqual(normalizeNodes({ nodes: [] }), []);
});

test("an answer that is no list of nodes is a failed read, not an empty one", () => {
  for (const raw of [null, "<html>", { error: "not found" }]) {
    assert.throws(() => normalizeNodes(raw), /not a list of nodes/);
  }
});

test("cores and limits read as the row says them", () => {
  assert.equal(cpuLimit("max 100000"), null);
  assert.equal(cpuLimit("250000 100000"), 2.5);
  assert.equal(cpuLimit(""), null);
  assert.equal(coresText({ cores: 10, cpu_limit: 6 }), "10 (6 allowed)");
  assert.equal(coresText({ cores: 16, cpu_limit: null }), "16");
});

/** Issue #85: nodes reached over tcp or udp, directly or through hops, as
 * `/api/nodes` sends them: where each is reached (ssh destination, endpoint)
 * withheld by the server; one that slips through is never read. */
const REACHED = {
  nodes: [
    { name: "gw", state: "live", transport: "tcp", via: [], mode: "direct" },
    { name: "edge", state: "live", transport: "udp", via: ["gw", "relay-hk"], mode: "hole_punch" },
    { name: "inner", state: "drained", transport: "tcp", via: ["gw"] },
    { name: "jumped", state: "live", transport: "ssh", endpoint: "leak", via: ["bastion"] },
    { name: "odd", state: "live", transport: "quic", via: "gw", mode: "mesh" },
  ],
};

test("each node says how it is reached: transport, mode and hops, defaults read from the hops", () => {
  const rows = Object.fromEntries(normalizeNodes(REACHED).map((row) => [row.name, row]));
  const reach = (name: string) => {
    const { transport, mode, via } = rows[name]!;
    return { transport, mode, via };
  };
  assert.deepEqual(reach("gw"), { transport: "tcp", mode: "direct", via: [] });
  assert.deepEqual(reach("edge"), { transport: "udp", mode: "hole_punch", via: ["gw", "relay-hk"] });
  assert.deepEqual(reach("inner"), { transport: "tcp", mode: "relay", via: ["gw"] });
  assert.deepEqual(reach("jumped"), { transport: "ssh", mode: "relay", via: ["bastion"] });
  assert.ok(!("endpoint" in rows.jumped!), "no endpoint is kept");
  // Values it does not know read as an old join's.
  assert.deepEqual(reach("odd"), { transport: "ssh", mode: "direct", via: [] });
});

test("the badge and the hops read as the row says them, as the CLI says them", () => {
  assert.equal(reachText({ transport: "ssh", mode: "direct" }), "ssh");
  assert.equal(reachText({ transport: "ssh", mode: "relay" }), "ssh/relay");
  assert.equal(reachText({ transport: "tcp", mode: "direct" }), "tcp/direct");
  assert.equal(reachText({ transport: "udp", mode: "hole_punch" }), "udp/hole_punch");
  assert.equal(viaText({ via: [] }), null);
  assert.equal(viaText({ via: ["relay-hk", "edge-gw"] }), "via relay-hk → edge-gw");
});

/** Issue #91: each node's `power` and the low-battery soft drain, as
 * `/api/nodes` sends them (serve.rs `nodes`, crate nodes/power.rs
 * `with_soft_drain`). */
const POWERED = {
  nodes: [
    {
      name: "laptop",
      state: "live",
      power: { on_ac: false, battery_pct: 14, charging: false, remaining_mins: 52 },
      low_battery_drain: true,
      effective_drained: true,
      schedulable: false,
    },
    {
      name: "mac",
      state: "live",
      power: { on_ac: true, battery_pct: 88, charging: true, remaining_mins: 75 },
      low_battery_drain: false,
      effective_drained: false,
      schedulable: true,
    },
    {
      name: "desk",
      state: "drained",
      power: null,
      low_battery_drain: false,
      effective_drained: true,
      schedulable: false,
    },
    { name: "old", state: "drained", power: { battery_pct: 50 } },
  ],
};

test("a node's power and soft drain are read as the server says them", () => {
  const rows = Object.fromEntries(normalizeNodes(POWERED).map((row) => [row.name, row]));
  assert.deepEqual(rows.laptop!.power, { on_ac: false, battery_pct: 14, charging: false, remaining_mins: 52 });
  assert.equal(rows.laptop!.low_battery_drain, true);
  assert.equal(rows.laptop!.effective_drained, true);
  assert.equal(rows.laptop!.schedulable, false);
  assert.equal(rows.mac!.schedulable, true);
  assert.equal(rows.desk!.power, null);
  assert.equal(rows.desk!.effective_drained, true);
  // A power without `on_ac` is none; an older server's drained node is
  // still effectively drained, its eligibility unsaid.
  assert.equal(rows.old!.power, null);
  assert.equal(rows.old!.effective_drained, true);
  assert.equal(rows.old!.schedulable, null);
});

test("the power reads as the CLI says it, with its tone", () => {
  assert.equal(powerText({ power: null }), null);
  assert.equal(
    powerText({ power: { on_ac: false, battery_pct: 57, charging: false, remaining_mins: 192 } }),
    "battery 57% discharging 3h12m",
  );
  assert.equal(powerText({ power: { on_ac: true, battery_pct: 100, charging: false, remaining_mins: null } }), "AC 100%");
  assert.equal(powerText({ power: { on_ac: true, battery_pct: null, charging: false, remaining_mins: null } }), "AC");
  assert.equal(powerText({ power: { on_ac: true, battery_pct: 40, charging: true, remaining_mins: 5 } }), "AC 40% charging 0h05m");
  const on = (on_ac: boolean, charging = false) => ({ on_ac, battery_pct: 50, charging, remaining_mins: null });
  assert.equal(powerTone({ power: null, low_battery_drain: false }), null);
  assert.equal(powerTone({ power: on(false), low_battery_drain: true }), "low");
  assert.equal(powerTone({ power: on(false), low_battery_drain: false }), "draining");
  assert.equal(powerTone({ power: on(true), low_battery_drain: false }), "ok");
  assert.equal(powerTone({ power: on(false, true), low_battery_drain: false }), "ok");
  // Out of range values are clamped, not trusted.
  assert.deepEqual(powerOf({ on_ac: false, battery_pct: 140, remaining_mins: -3 }), {
    on_ac: false,
    battery_pct: 100,
    charging: false,
    remaining_mins: null,
  });
});

test("node build_sha and node_version are normalized from top-level or heartbeat, with null fallbacks", () => {
  const fullSha = "e3f8ca5a66214f0a47f80878c2ceb97a76301dbb";
  const rows = Object.fromEntries(
    normalizeNodes({
      nodes: [
        { name: "v1-full", state: "live", build_sha: `  ${fullSha}  `, node_version: " 0.1.0 " },
        {
          name: "v1-beat",
          state: "live",
          build_sha: null,
          node_version: "",
          heartbeat: { at_ms: 1000, build_sha: "abcdef123456", node_version: "v0.2.1" },
        },
        { name: "v1-empty", state: "live", build_sha: "   ", node_version: 123 },
        { name: "legacy", state: "drained" },
      ],
    }).map((row) => [row.name, row]),
  );

  assert.equal(rows["v1-full"]?.build_sha, fullSha);
  assert.equal(rows["v1-full"]?.node_version, "0.1.0");
  assert.equal(rows["v1-beat"]?.build_sha, "abcdef123456");
  assert.equal(rows["v1-beat"]?.node_version, "v0.2.1");
  assert.equal(rows["v1-empty"]?.build_sha, null);
  assert.equal(rows["v1-empty"]?.node_version, null);
  assert.equal(rows.legacy?.build_sha, null);
  assert.equal(rows.legacy?.node_version, null);

  assert.deepEqual(normalizeNodeList(undefined), []);
  assert.deepEqual(normalizeNodeList(null), []);
  assert.equal(normalizeNodeList([{ name: "fleet-only", state: "live", build_sha: fullSha }]).length, 1);
});

test("shortBuildSha, buildShaBadge, and nodeVersionText format telemetry and handle missing/null fields", () => {
  const fullSha = "e3f8ca5a66214f0a47f80878c2ceb97a76301dbb";
  assert.equal(shortBuildSha(fullSha), "e3f8ca5a");
  assert.equal(shortBuildSha(fullSha, 12), "e3f8ca5a6621");
  assert.equal(shortBuildSha("abc1234"), "abc1234");
  assert.equal(shortBuildSha("  9f8e7d6c5b4a  "), "9f8e7d6c");
  assert.equal(shortBuildSha(null), null);
  assert.equal(shortBuildSha(undefined), null);
  assert.equal(shortBuildSha(""), null);
  assert.equal(shortBuildSha("   "), null);

  assert.deepEqual(buildShaBadge({ build_sha: fullSha }), {
    short: "e3f8ca5a",
    full: fullSha,
  });
  assert.deepEqual(buildShaBadge({ build_sha: "abc1234" }), {
    short: "abc1234",
    full: "abc1234",
  });
  assert.equal(buildShaBadge({ build_sha: null }), null);
  assert.equal(buildShaBadge({ build_sha: "" }), null);
  assert.equal(buildShaBadge({ build_sha: "  " }), null);

  assert.equal(nodeVersionText({ node_version: "0.1.0" }), "v0.1.0");
  assert.equal(nodeVersionText({ node_version: " 1.4.2-rc1 " }), "v1.4.2-rc1");
  assert.equal(nodeVersionText({ node_version: "v0.3.0" }), "v0.3.0");
  assert.equal(nodeVersionText({ node_version: "dev-build" }), "dev-build");
  assert.equal(nodeVersionText({ node_version: null }), null);
  assert.equal(nodeVersionText({ node_version: "" }), null);
  assert.equal(nodeVersionText({ node_version: "   " }), null);
});

test("mergeNodeRows combines /api/nodes and /api/fleet node payloads without losing telemetry", () => {
  const apiNodes = normalizeNodeList([
    { name: "alpha", state: "live", build_sha: null, node_version: null },
    { name: "beta", state: "live", build_sha: "1111222233334444", node_version: "0.2.0" },
  ]);
  const fleetNodes = normalizeNodeList([
    { name: "alpha", state: "live", build_sha: "aaaa1111bbbb2222", node_version: "0.1.0" },
    { name: "beta", state: "live", build_sha: "9999888877776666", node_version: "0.1.0" },
    { name: "gamma", state: "drained", build_sha: "cccc3333dddd4444", node_version: "0.1.5" },
  ]);

  const merged = mergeNodeRows(apiNodes, fleetNodes);
  assert.deepEqual(
    merged.map((row) => [row.name, row.build_sha, row.node_version]),
    [
      ["alpha", "aaaa1111bbbb2222", "0.1.0"],
      ["beta", "1111222233334444", "0.2.0"],
      ["gamma", "cccc3333dddd4444", "0.1.5"],
    ],
  );
  assert.deepEqual(mergeNodeRows(null, fleetNodes).map((row) => row.name), ["alpha", "beta", "gamma"]);
  assert.deepEqual(mergeNodeRows(apiNodes, undefined).map((row) => row.name), ["alpha", "beta"]);
  assert.deepEqual(mergeNodeRows(null, null), []);
});

test("enrolled v1 nodes from PR #203 /api/nodes normalize state, last_beat_ms, drained, and telemetry", () => {
  const sha = "0123456789abcdef0123456789abcdef01234567";
  const rows = Object.fromEntries(
    normalizeNodes({
      nodes: [
        {
          name: "n252",
          proto: "node-v1",
          state: "active",
          drained: false,
          degraded: false,
          lost: false,
          last_beat_ms: 1_000_000,
          build_sha: sha,
          node_version: "0.1.0",
          effective_drained: false,
          schedulable: true,
          arch: "x86_64",
          os: "linux",
          labels: ["linux", "x86_64"],
          cores: 192,
          mem_total: 2000 * GIB,
          disk_total: 3460 * GIB,
          heartbeat: {
            at_ms: 1_000_000,
            load1: 19.2,
            mem_available: 1000 * GIB,
            tmpfs_free_mb: 250_000,
            tmpfs_total_mb: 262_144,
          },
          cpu_pct: 10.0,
          mem_used_pct: 50.0,
        },
        {
          name: "n-drained",
          proto: "node-v1",
          state: "active,drained",
          drained: true,
          last_beat_ms: 1_000_100,
          effective_drained: true,
          schedulable: false,
        },
        {
          name: "n-degraded",
          proto: "node-v1",
          state: "active,degraded",
          drained: false,
          degraded: true,
          last_beat_ms: 1_000_200,
          effective_drained: false,
          schedulable: false,
        },
        {
          name: "n-lost",
          proto: "node-v1",
          state: "lost",
          drained: false,
          lost: true,
          last_beat_ms: 800_000,
          schedulable: false,
        },
        {
          name: "n-lost-drained",
          proto: "node-v1",
          state: "lost,drained",
          drained: true,
          lost: true,
          last_beat_ms: 700_000,
          effective_drained: true,
          schedulable: false,
        },
        {
          name: "n-revoked",
          proto: "node-v1",
          state: "revoked",
        },
      ],
    }).map((row) => [row.name, row]),
  );

  assert.equal(rows.n252?.state, "live");
  assert.equal(rows.n252?.sampled_ms, 1_000_000);
  assert.equal(rows.n252?.build_sha, sha);
  assert.equal(rows.n252?.node_version, "0.1.0");
  assert.equal(rows.n252?.effective_drained, false);
  assert.equal(rows.n252?.schedulable, true);
  assert.equal(rows.n252?.arch, "x86_64");
  assert.equal(rows.n252?.os, "linux");
  assert.equal(rows.n252?.cores, 192);
  assert.equal(rows.n252?.mem_bytes, 2000 * GIB);
  assert.equal(rows.n252?.disk_total_bytes, 3460 * GIB);
  assert.equal(rows.n252?.cpu_pct, 10.0);
  assert.equal(rows.n252?.mem_used_pct, 50.0);
  assert.equal(rows.n252?.tmpfs_free_mb, 250_000);

  assert.equal(rows["n-drained"]?.state, "drained");
  assert.equal(rows["n-drained"]?.effective_drained, true);
  assert.equal(rows["n-drained"]?.sampled_ms, 1_000_100);

  assert.equal(rows["n-degraded"]?.state, "live");
  assert.equal(rows["n-degraded"]?.schedulable, false);

  assert.equal(rows["n-lost"]?.state, "lost");
  assert.equal(rows["n-lost"]?.sampled_ms, 800_000);

  assert.equal(rows["n-lost-drained"]?.state, "lost");
  assert.equal(rows["n-lost-drained"]?.effective_drained, true);

  assert.equal(rows["n-revoked"], undefined);
});

test("rolloutOf parses every closed state and rolloutText mirrors the Rust contract", () => {
  const target = "0123456789abcdef0123456789abcdef01234567";

  const current = rolloutOf({ state: "current", tag: "v0.8.0", text: "server-text-ignored" });
  assert.deepEqual(current, { state: "current", tag: "v0.8.0" });
  assert.equal(rolloutText(current!), "current");
  assert.equal(rolloutTone(current!), "ok");

  const behind = rolloutOf({ state: "behind", tag: "v0.8.0" });
  assert.deepEqual(behind, { state: "behind", tag: "v0.8.0" });
  assert.equal(rolloutText(behind!), "behind");
  assert.equal(rolloutTone(behind!), "warn");

  const upgradingTag = rolloutOf({
    state: "upgrading",
    seq: 7,
    tag: "v0.8.0",
    build_sha: target,
  });
  assert.deepEqual(upgradingTag, { state: "upgrading", seq: 7, tag: "v0.8.0", build_sha: target });
  assert.equal(rolloutText(upgradingTag!), "upgrading to v0.8.0");
  assert.equal(rolloutTone(upgradingTag!), "info");

  // A stale-seq upgrading block has tag null and names the 12-char prefix.
  const upgradingSha = rolloutOf({
    state: "upgrading",
    seq: 4,
    tag: null,
    build_sha: target,
  });
  assert.equal(rolloutText(upgradingSha!), "upgrading to 0123456789ab");

  const reasons: Array<[string, string]> = [
    ["fetch_failed", "rolled back from v0.8.0: fetch failed"],
    ["verify_failed", "rolled back from v0.8.0: verify failed"],
    ["crash_loop", "rolled back from v0.8.0: crash loop"],
    ["no_beat", "rolled back from v0.8.0: no beat within 120 s"],
  ];
  for (const [reason, expected] of reasons) {
    const rolledBack = rolloutOf({
      state: "rolled_back",
      seq: 2,
      tag: "v0.8.0",
      build_sha: target,
      reason,
      reason_text: "ignored-server-text",
    });
    assert.ok(rolledBack, `expected parse for ${reason}`);
    assert.equal(rolledBack?.state, "rolled_back");
    if (rolledBack?.state === "rolled_back") assert.equal(rolledBack.reason, reason);
    assert.equal(rolloutText(rolledBack!), expected, reason);
    assert.equal(rolloutTone(rolledBack!), "bad");
  }
});

test("rolloutOf fails closed on malformed or unknown projections", () => {
  const bad = [
    null,
    undefined,
    "current",
    {},
    { state: "nope" },
    { state: "current" },
    { state: "current", tag: "" },
    { state: "current", tag: 7 },
    { state: "upgrading", seq: 0, tag: "v1", build_sha: "0123456789abcdef" },
    { state: "upgrading", seq: 1.5, tag: "v1", build_sha: "0123456789abcdef" },
    { state: "upgrading", seq: Number.MAX_SAFE_INTEGER + 1, tag: "v1", build_sha: "0123456789abcdef" },
    { state: "upgrading", seq: 1, tag: "v1", build_sha: "012345" }, // too short
    { state: "upgrading", seq: 1, tag: "v1", build_sha: "g".repeat(40) }, // non-hex
    { state: "upgrading", seq: 1, tag: 0, build_sha: "0123456789abcdef" },
    { state: "upgrading", seq: 1, tag: "", build_sha: "0123456789abcdef" },
    { state: "rolled_back", seq: 1, tag: "v1", build_sha: "0123456789abcdef" }, // missing reason
    {
      state: "rolled_back",
      seq: 1,
      tag: "v1",
      build_sha: "0123456789abcdef",
      reason: "timeout",
    },
    {
      state: "rolled_back",
      seq: 1,
      tag: "",
      build_sha: "0123456789abcdef",
      reason: "no_beat",
    },
  ];
  for (const raw of bad) assert.equal(rolloutOf(raw), null, `should reject ${JSON.stringify(raw)}`);
});

test("rolloutOf validates release tag grammar aligned to the SQL CHECK", () => {
  const target = "0123456789abcdef0123456789abcdef01234567";
  // Accepted: the same alphabet/bounds as the R3 SQL CHECK
  // (`tag <> 'v' and tag ~ '^v?[A-Za-z0-9._-]{1,64}$'`) and the Rust
  // `valid_tag`/`is_release_tag` (strip exactly one optional leading v, then
  // 1..=64 body chars). R3 closes the bare-"v" backtracking divergence in
  // all three grammars: the plain regex accepts "v" because the optional
  // `v?` matches empty and the body class consumes the v, so SQL adds
  // `tag <> 'v'` and the web regex adds `(?!v$)`. `"vv"` stays accepted by
  // all three (Rust strips one v and validates the body "v").
  const goodTags = [
    "v0.7.0",
    "0.1.7",
    "v1",
    "v-",
    "vv",
    "release-2026.12.02_rc1",
    `v${"a".repeat(64)}`,
    "a".repeat(64),
  ];
  for (const tag of goodTags) {
    assert.deepEqual(rolloutOf({ state: "current", tag }), { state: "current", tag }, `accept current ${tag}`);
    assert.ok(rolloutOf({ state: "behind", tag }), `accept behind ${tag}`);
    assert.ok(
      rolloutOf({ state: "upgrading", seq: 1, tag, build_sha: target }),
      `accept upgrading ${tag}`,
    );
    assert.ok(
      rolloutOf({ state: "rolled_back", seq: 1, tag, build_sha: target, reason: "no_beat" }),
      `accept rolled_back ${tag}`,
    );
  }
  // Rejected: the bare literal "v" (R3 parity), whitespace/control/path/
  // separator chars and overlong/empty. The raw value is tested (no trim),
  // so trailing newline/space must fail.
  const badTags = [
    "v",
    "v0.7.0 bad",
    "v0.7.0\n",
    "v0.7.0\r\n",
    "v0.7.0 ",
    "v0.7.0\t",
    "v0.7.0\x00",
    "../v1",
    "/v1",
    "v/v1",
    "v0.7.0!",
    "v0.7.0@x",
    "v0.7.0\\x",
    `v${"a".repeat(65)}`,
    "a".repeat(65),
    "",
  ];
  for (const tag of badTags) {
    assert.equal(
      rolloutOf({ state: "current", tag }),
      null,
      `reject current tag ${JSON.stringify(tag)}`,
    );
    assert.equal(
      rolloutOf({ state: "behind", tag }),
      null,
      `reject behind tag ${JSON.stringify(tag)}`,
    );
    assert.equal(
      rolloutOf({ state: "upgrading", seq: 1, tag, build_sha: target }),
      null,
      `reject upgrading tag ${JSON.stringify(tag)}`,
    );
    assert.equal(
      rolloutOf({ state: "rolled_back", seq: 1, tag, build_sha: target, reason: "no_beat" }),
      null,
      `reject rolled_back tag ${JSON.stringify(tag)}`,
    );
  }
  // Non-string tag values fail closed for every state that requires a tag.
  for (const tag of [1, true, {}, []]) {
    assert.equal(rolloutOf({ state: "current", tag }), null, `current tag ${JSON.stringify(tag)}`);
    assert.equal(rolloutOf({ state: "behind", tag }), null, `behind tag ${JSON.stringify(tag)}`);
    assert.equal(
      rolloutOf({ state: "upgrading", seq: 1, tag, build_sha: target }),
      null,
      `upgrading tag ${JSON.stringify(tag)}`,
    );
    assert.equal(
      rolloutOf({ state: "rolled_back", seq: 1, tag, build_sha: target, reason: "no_beat" }),
      null,
      `rolled_back tag ${JSON.stringify(tag)}`,
    );
  }
  // `tag: null` is the ONE legitimate non-string tag: a stale-seq upgrading
  // block names its target via the 12-char build prefix.
  assert.deepEqual(
    rolloutOf({ state: "upgrading", seq: 1, tag: null, build_sha: target }),
    { state: "upgrading", seq: 1, tag: null, build_sha: target },
  );
  // Null tags are rejected for the tag-bearing states.
  assert.equal(rolloutOf({ state: "current", tag: null }), null);
  assert.equal(rolloutOf({ state: "behind", tag: null }), null);
  assert.equal(
    rolloutOf({ state: "rolled_back", seq: 1, tag: null, build_sha: target, reason: "no_beat" }),
    null,
  );
});

test("normalizeNodeList carries rollout and mergeNodeRows fills it from the peer", () => {
  const answer = {
    nodes: [
      {
        name: "a",
        state: "active",
        rollout: { state: "current", tag: "v0.8.0" },
      },
      {
        name: "b",
        state: "active",
        rollout: {
          state: "rolled_back",
          seq: 3,
          tag: "v0.8.0",
          build_sha: "0123456789abcdef0123456789abcdef01234567",
          reason: "no_beat",
        },
      },
      { name: "c", state: "active" },
    ],
  };
  const rows = normalizeNodes(answer);
  assert.equal(rows[0]?.rollout?.state, "current");
  assert.equal(rolloutText(rows[0]!.rollout!), "current");
  assert.equal(rows[1]?.rollout?.state, "rolled_back");
  assert.equal(rolloutText(rows[1]!.rollout!), "rolled back from v0.8.0: no beat within 120 s");
  assert.equal(rows[2]?.rollout, null);

  // Primary row lacks rollout; the /api/fleet peer supplies it.
  const primary = normalizeNodes({ nodes: [{ name: "a", state: "active" }] });
  const fallback = normalizeNodeList([
    { name: "a", state: "active", rollout: { state: "behind", tag: "v0.9.0" } },
  ]);
  const merged = mergeNodeRows(primary, fallback);
  assert.equal(merged[0]?.rollout?.state, "behind");
  assert.equal(rolloutText(merged[0]!.rollout!), "behind");

  // A primary rollout wins over the peer's.
  const mergedWins = mergeNodeRows(rows, fallback);
  const a = mergedWins.find((r) => r.name === "a");
  assert.equal(a?.rollout?.state, "current");
});
