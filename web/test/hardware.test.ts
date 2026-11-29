import assert from "node:assert/strict";
import { test } from "node:test";

import {
  formatBucketLabel,
  formatCompactTokens,
  formatMemBytes,
  formatPct,
  hardwareUrl,
  normalizeHardware,
} from "../src/hardware.ts";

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
