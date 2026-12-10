import assert from "node:assert/strict";
import { test } from "node:test";

import {
  diskSpace,
  formatBucketLabel,
  formatCompactTokens,
  formatMemBytes,
  formatPct,
  hardwareUrl,
  isolatedIndices,
  nearestBucket,
  normalizeHardware,
  pctAxisScale,
  physicalDisks,
  telemetryCoverage,
  trafficTone,
  trafficUsedPct,
  usedOfTotalText,
  type HardwareNodeTraffic,
  type HardwareSeriesPoint,
} from "../src/hardware.ts";
import { rolloutText } from "../src/nodes.ts";
import { Validated } from "../src/validated.ts";

const GIB = 1024 ** 3;

test("hardwareUrl builds canonical query strings and encodes node names", () => {
  assert.equal(hardwareUrl(), "/api/hardware?window=24h");
  assert.equal(hardwareUrl("1h", "all"), "/api/hardware?window=1h");
  assert.equal(hardwareUrl("7d", "n252.prod"), "/api/hardware?window=7d&node=n252.prod");
  assert.equal(hardwareUrl("6h", "mac 24"), "/api/hardware?window=6h&node=mac%2024");
});

test("normalizeHardware parses nodes, series, and summary strictly and rejects invalid shapes", () => {
  for (const bad of [null, "html", {}, { nodes: [] }, { series: [] }]) {
    assert.throws(() => normalizeHardware(bad), /not a valid hardware telemetry payload/);
  }

  const parsed = normalizeHardware({
    generated_at_ms: 1_794_224_000_000,
    window: "6h",
    since_ms: 1_794_202_400_000,
    until_ms: 1_794_224_000_000,
    step_ms: 300_000,
    selected_node: null,
    tokens_scope: "fleet",
    summary: {
      current_cpu_pct: 12.8,
      avg_cpu_pct: 15.2,
      peak_cpu_pct: 48.0,
      current_mem_used_pct: 31.5,
      avg_mem_used_pct: 30.1,
      peak_mem_used_pct: 36.2,
      total_tokens: 4_500_000,
      input_tokens: 300_000,
      output_tokens: 120_000,
      cache_tokens: 4_080_000,
      total_usd: 2.34,
      live_nodes: 2,
      total_nodes: 2,
      total_cores: 202,
      total_mem_bytes: 2000 * GIB,
      used_mem_bytes: 630 * GIB,
    },
    nodes: [
      {
        name: "n252",
        kind: "node-v1",
        state: "live",
        schedulable: true,
        arch: "x86_64",
        os: "linux",
        labels: ["linux", "x86_64"],
        cores: 192,
        load1: 24.5,
        cpu_pct: 12.8,
        mem_total_bytes: 1900 * GIB,
        mem_available_bytes: 1300 * GIB,
        mem_used_bytes: 600 * GIB,
        mem_used_pct: 31.6,
        disk_total_bytes: 3400 * GIB,
        tmpfs_free_mb: 240_000,
        tmpfs_total_mb: 262_144,
        gpu: null,
        power: null,
        build_sha: "abc12345",
        node_version: "0.1.0",
        last_seen_ms: 1_794_223_990_000,
        samples_count: 72,
      },
      {
        name: "control-plane",
        kind: "control-plane",
        state: "live",
        arch: "x86_64",
        os: "linux",
        cores: 1,
        load1: 0.25,
        cpu_pct: 25.0,
        mem_total_bytes: 2 * GIB,
        mem_used_bytes: 1 * GIB,
        mem_used_pct: 50.0,
        samples_count: 72,
      },
    ],
    series: [
      {
        at_ms: 1_794_202_400_000,
        cpu_pct: 14.0,
        load1: 26.8,
        mem_used_pct: 30.2,
        mem_used_bytes: 604 * GIB,
        mem_total_bytes: 2000 * GIB,
        tokens: 850_000,
        input_tokens: 60_000,
        output_tokens: 20_000,
        cache_tokens: 770_000,
        usd: 0.45,
        samples: 2,
      },
    ],
  });

  assert.equal(parsed.window, "6h");
  assert.equal(parsed.nodes.length, 2);
  assert.equal(parsed.nodes[0]?.arch, "x86_64");
  assert.equal(parsed.nodes[0]?.tmpfs_free_mb, 240_000);
  assert.equal(parsed.series[0]?.tokens, 850_000);
  assert.equal(parsed.summary.total_cores, 202);
});

test("hardware formatters format tokens, percentages, memory, and bucket labels cleanly", () => {
  assert.equal(formatCompactTokens(0), "0");
  assert.equal(formatCompactTokens(840), "840");
  assert.equal(formatCompactTokens(4_500), "4.5K");
  assert.equal(formatCompactTokens(125_000), "125K");
  assert.equal(formatCompactTokens(3_200_000), "3.2M");
  assert.equal(formatCompactTokens(null), "—");

  assert.equal(formatPct(12.34), "12.3%");
  assert.equal(formatPct(null), "—");

  assert.equal(formatMemBytes(512 * 1024 ** 2), "512M");
  assert.equal(formatMemBytes(7.5 * GIB), "7.5G");
  assert.equal(formatMemBytes(2048 * GIB), "2.0T");
  assert.equal(formatMemBytes(null), "—");

  const label24 = formatBucketLabel(1_794_224_000_000, "24h");
  assert.match(label24, /^\d{2}:\d{2}$/);
  const label7d = formatBucketLabel(1_794_224_000_000, "7d");
  assert.match(label7d, /^\d{1,2}\/\d{1,2} \d{2}:\d{2}$/);
});

const STEP = 60_000;
function point(i: number, over: Partial<HardwareSeriesPoint> = {}): HardwareSeriesPoint {
  return {
    at_ms: 1_000_000 + i * STEP,
    cpu_pct: null,
    load1: null,
    mem_used_pct: null,
    mem_used_bytes: null,
    mem_total_bytes: null,
    tokens: 0,
    input_tokens: 0,
    output_tokens: 0,
    cache_tokens: 0,
    usd: 0,
    samples: 0,
    ...over,
  };
}

test("telemetryCoverage says empty, warming (1–2 sampled buckets) and ready, and which measures exist", () => {
  const empty = telemetryCoverage(Array.from({ length: 48 }, (_, i) => point(i, { tokens: i === 3 ? 900 : 0 })));
  assert.equal(empty.phase, "empty");
  assert.equal(empty.hasCpu, false);
  assert.equal(empty.hasTokens, true);
  assert.equal(empty.maxTokens, 900);

  const warming = telemetryCoverage([
    ...Array.from({ length: 47 }, (_, i) => point(i)),
    point(47, { cpu_pct: 12.5, mem_used_pct: 31.6, samples: 3 }),
  ]);
  assert.deepEqual(
    { phase: warming.phase, sampled: warming.sampledBuckets, samples: warming.totalSamples, tokens: warming.hasTokens },
    { phase: "warming", sampled: 1, samples: 3, tokens: false },
  );

  const ready = telemetryCoverage(Array.from({ length: 5 }, (_, i) => point(i, { mem_used_pct: 30 + i, samples: 1 })));
  assert.equal(ready.phase, "ready");
  assert.equal(ready.hasMem, true);
  assert.equal(ready.hasCpu, false);
  assert.equal(telemetryCoverage([]).phase, "empty");
});

test("isolatedIndices marks lone readings a line cannot draw; nearestBucket finds the hovered bucket", () => {
  const series = [
    point(0, { cpu_pct: 10 }),
    point(1),
    point(2, { cpu_pct: 20 }),
    point(3, { cpu_pct: 25 }),
    point(4),
    point(5, { cpu_pct: 40 }),
  ];
  assert.deepEqual(isolatedIndices(series, (pt) => pt.cpu_pct), [0, 5]);
  assert.deepEqual(isolatedIndices([point(0, { cpu_pct: 1 })], (pt) => pt.cpu_pct), [0]);
  assert.deepEqual(isolatedIndices(series, (pt) => pt.mem_used_pct), []);

  assert.equal(nearestBucket([], 5), -1);
  assert.equal(nearestBucket(series, 0), 0);
  assert.equal(nearestBucket(series, series[2]!.at_ms + STEP * 0.4), 2);
  assert.equal(nearestBucket(series, series[2]!.at_ms + STEP * 0.6), 3);
  assert.equal(nearestBucket(series, Number.MAX_SAFE_INTEGER), 5);
  assert.equal(nearestBucket(series, Number.NaN), -1);
});

test("diskSpace prefers free space, falls back to capacity, and usedOfTotalText stays compact", () => {
  assert.deepEqual(diskSpace(120 * GIB, 3400 * GIB), { kind: "free", free_bytes: 120 * GIB, total_bytes: 3400 * GIB });
  assert.deepEqual(diskSpace(74 * GIB, null), { kind: "free", free_bytes: 74 * GIB, total_bytes: null });
  assert.deepEqual(diskSpace(null, 3400 * GIB), { kind: "total", total_bytes: 3400 * GIB });
  assert.equal(diskSpace(null, null), null);

  assert.equal(usedOfTotalText(604 * GIB, 1946 * GIB), "604G / 1.9T");
  assert.equal(usedOfTotalText(null, 31 * GIB), "31G");
  assert.equal(usedOfTotalText(null, null), "—");
});

test("normalizeHardware parses physical/memory disks strictly and physicalDisks filters and orders", () => {
  const parsed = normalizeHardware({
    summary: {
      total_disk_bytes: 7_200 * GIB,
      free_disk_bytes: 4_500 * GIB,
    },
    nodes: [
      {
        name: "n252",
        kind: "node-v1",
        disk_total_bytes: 7_200 * GIB,
        disk_free_bytes: 4_500 * GIB,
        ephemeral_ram_budget_bytes: 1_500 * GIB,
        disks: [
          { mount_point: "/dev/shm", fs_type: "tmpfs", role: "memory", total_bytes: 1000 * GIB, avail_bytes: 1000 * GIB, used_pct: 0 },
          { mount_point: "/data01", fs_type: "xfs", role: "data", total_bytes: 3500 * GIB, avail_bytes: 3000 * GIB, used_pct: 14 },
          { mount_point: "/data00", fs_type: "xfs", role: "data", total_bytes: 3500 * GIB, avail_bytes: 1455 * GIB, used_pct: 58 },
          { mount_point: "/", fs_type: "ext4", role: "root", total_bytes: 99 * GIB, avail_bytes: 45 * GIB, used_pct: 55 },
          // Malformed disk entries must be dropped safely.
          { mount_point: "/bad", fs_type: "xfs", role: "nvme", total_bytes: 100, avail_bytes: 50, used_pct: 50 },
          { mount_point: "/overflow", fs_type: "xfs", role: "data", total_bytes: 100, avail_bytes: 200, used_pct: 50 },
        ],
      },
    ],
    series: [],
  });

  assert.equal(parsed.summary.total_disk_bytes, 7_200 * GIB);
  assert.equal(parsed.summary.free_disk_bytes, 4_500 * GIB);
  const node = parsed.nodes[0]!;
  assert.equal(node.ephemeral_ram_budget_bytes, 1_500 * GIB);
  assert.equal(node.disks.length, 4);
  assert.deepEqual(
    physicalDisks(node.disks).map((d) => [d.role, d.mount_point]),
    [
      ["root", "/"],
      ["data", "/data00"],
      ["data", "/data01"],
    ],
  );
});

test("normalizeHardware carries the Issue #350 rollout verdict on node cards", () => {
  const target = "0123456789abcdef0123456789abcdef01234567";
  const parsed = normalizeHardware({
    nodes: [
      {
        name: "upgrader",
        kind: "node-v1",
        rollout: { state: "upgrading", seq: 5, tag: "v0.9.0", build_sha: target },
      },
      {
        name: "rolled-back",
        kind: "node-v1",
        rollout: {
          state: "rolled_back",
          seq: 5,
          tag: "v0.9.0",
          build_sha: target,
          reason: "no_beat",
        },
      },
      {
        name: "current",
        kind: "node-v1",
        rollout: { state: "current", tag: "v0.9.0" },
      },
      {
        name: "p1-only",
        kind: "node-p1",
      },
      {
        name: "malformed",
        kind: "node-v1",
        rollout: { state: "rolled_back", seq: 1, tag: "v0.9.0", reason: "timeout" },
      },
    ],
    series: [],
  });

  const byName = new Map(parsed.nodes.map((n) => [n.name, n]));
  assert.equal(rolloutText(byName.get("upgrader")!.rollout!), "upgrading to v0.9.0");
  assert.equal(
    rolloutText(byName.get("rolled-back")!.rollout!),
    "rolled back from v0.9.0: no beat within 120 s",
  );
  assert.equal(rolloutText(byName.get("current")!.rollout!), "current");
  // P1/control-plane cards and malformed projections normalize to null.
  assert.equal(byName.get("p1-only")!.rollout, null);
  assert.equal(byName.get("malformed")!.rollout, null);
});

test("normalizeHardware rejects malformed elements and Validated evicts them on peek and 304", async () => {
  for (const bad of [
    { nodes: [null], series: [] },
    { nodes: [{}], series: [] },
    { nodes: [], series: [false] },
    { nodes: [], series: [{}] },
    { nodes: [], series: [], summary: "bad" },
  ]) {
    assert.throws(() => normalizeHardware(bad), /not a valid hardware telemetry payload/);
  }

  const evicted: string[] = [];
  const seenHeaders: Array<string | undefined> = [];
  let calls = 0;
  const reads = new Validated(
    async (_url, init) => {
      calls += 1;
      const headers = (init.headers ?? {}) as Record<string, string>;
      seenHeaders.push(headers["If-None-Match"]);
      if (calls === 1) {
        return new Response(null, { status: 304, headers: { ETag: 'W/"bad"' } });
      }
      return new Response(JSON.stringify({ nodes: [], series: [], window: "24h" }), {
        status: 200,
        headers: { ETag: 'W/"clean"' },
      });
    },
    {
      onEvict: (url) => {
        evicted.push(url);
      },
    },
  );

  reads.seed("/api/hardware?window=24h", 'W/"bad"', { nodes: [null], series: [false] }, 0);
  assert.equal(reads.peek("/api/hardware?window=24h", normalizeHardware), null);
  assert.equal(reads.etagOf("/api/hardware?window=24h"), null);
  assert.deepEqual(evicted, ["/api/hardware?window=24h"]);

  reads.seed("/api/hardware?window=24h", 'W/"bad"', { nodes: [null], series: [false] }, 0);
  const res = await reads.read("/api/hardware?window=24h", normalizeHardware, {
    signal: new AbortController().signal,
    headers: {},
    fail: (s, d) => new Error(`${s}:${d}`),
  });
  assert.deepEqual(seenHeaders, ['W/"bad"', undefined]);
  assert.equal(reads.etagOf("/api/hardware?window=24h"), 'W/"clean"');
  assert.deepEqual(res.nodes, []);
  assert.deepEqual(res.series, []);
});

test("pctAxisScale keeps 0..100 by default and expands in 50% steps above 100%", () => {
  const mkPt = (cpu_pct: number | null, mem_used_pct: number | null): HardwareSeriesPoint => ({
    at_ms: 0, samples: 1, cpu_pct, load1: null, mem_used_pct, mem_used_bytes: null, mem_total_bytes: null, tokens: 0,
  });
  assert.deepEqual(pctAxisScale([]), { max: 100, ticks: [0, 25, 50, 75, 100], over100: false });
  assert.deepEqual(pctAxisScale([mkPt(99.5, 42)]), { max: 100, ticks: [0, 25, 50, 75, 100], over100: false });
  assert.deepEqual(pctAxisScale([mkPt(148, 3.1)]), { max: 150, ticks: [0, 50, 100, 150], over100: true });
  assert.deepEqual(pctAxisScale([mkPt(185, 10)]), { max: 200, ticks: [0, 50, 100, 150, 200], over100: true });
  assert.deepEqual(pctAxisScale([mkPt(148, 3.1)], { cpu: false, mem: true }), {
    max: 100, ticks: [0, 25, 50, 75, 100], over100: false,
  });
});

test("normalizeHardware parses relay cards and their monthly traffic, rejecting bad traffic", () => {
  const parsed = normalizeHardware({
    nodes: [
      {
        name: "hk-relay",
        kind: "relay",
        schedulable: false,
        traffic: {
          month: " 2026-12 ",
          tx_bytes: 5 * GIB,
          rx_bytes: 2 * GIB,
          cap_bytes: 10 * GIB,
          cap_kind: "hard",
          est_usd: 0.42,
          tier: "premium",
          tripped: false,
        },
      },
      { name: "cp", kind: "control-plane", traffic: { month: "2026-12", tx_bytes: 7, cap_bytes: 0, cap_kind: "soft", est_usd: -1, rx_bytes: -3 } },
      { name: "no-month", kind: "relay", traffic: { month: " ", tx_bytes: 1 } },
      { name: "neg-tx", kind: "relay", traffic: { month: "2026-12", tx_bytes: -1 } },
      { name: "junk", kind: "relay", traffic: "lots" },
      { name: "old", kind: "node-v1" },
    ],
    series: [],
  });
  const byName = new Map(parsed.nodes.map((n) => [n.name, n]));
  const relay = byName.get("hk-relay")!;
  assert.equal(relay.kind, "relay");
  assert.equal(relay.schedulable, false);
  assert.deepEqual(relay.traffic, {
    month: "2026-12",
    tx_bytes: 5 * GIB,
    rx_bytes: 2 * GIB,
    cap_bytes: 10 * GIB,
    cap_kind: "hard",
    est_usd: 0.42,
    tier: "premium",
    tripped: false,
  });
  assert.deepEqual(byName.get("cp")!.traffic, {
    month: "2026-12",
    tx_bytes: 7,
    rx_bytes: null,
    cap_bytes: null,
    cap_kind: null,
    est_usd: null,
    tier: null,
    tripped: false,
  });
  for (const name of ["no-month", "neg-tx", "junk", "old"]) assert.equal(byName.get(name)!.traffic, null, name);
  assert.equal(normalizeHardware({ nodes: [{ name: "x", kind: "bogus" }], series: [] }).nodes[0]!.kind, "node-v1");
});

test("trafficUsedPct and trafficTone: a hard cap warns at 80% and fails at 95%, a free tier only warns past it", () => {
  const t = (over: Partial<HardwareNodeTraffic>): HardwareNodeTraffic => ({
    month: "2026-12",
    tx_bytes: 0,
    rx_bytes: null,
    cap_bytes: 100,
    cap_kind: "hard",
    est_usd: null,
    tier: null,
    tripped: false,
    ...over,
  });
  assert.equal(trafficUsedPct(t({ tx_bytes: 25 })), 25);
  assert.equal(trafficUsedPct(t({ cap_bytes: null })), null);
  assert.equal(trafficTone(t({ tx_bytes: 79 })), "ok");
  assert.equal(trafficTone(t({ tx_bytes: 80 })), "warn");
  assert.equal(trafficTone(t({ tx_bytes: 95 })), "bad");
  assert.equal(trafficTone(t({ cap_kind: "free", tx_bytes: 99 })), "ok");
  assert.equal(trafficTone(t({ cap_kind: "free", tx_bytes: 150 })), "warn");
  assert.equal(trafficTone(t({ cap_kind: null, tx_bytes: 150 })), "ok");
  assert.equal(trafficTone(t({ cap_bytes: null })), "ok");
  assert.equal(trafficTone(t({ cap_bytes: null, tripped: true })), "bad");
  assert.equal(trafficTone(t({ cap_kind: "free", tx_bytes: 1, tripped: true })), "bad");
});
