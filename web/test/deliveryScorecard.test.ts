import assert from "node:assert/strict";
import { test } from "node:test";

import "./harness/tsxLoader.ts";

process.env.NODE_ENV = "production";

const installBrowserShim = (): void => {
  const storage = new Map<string, string>();
  const store = {
    getItem: (k: string) => storage.get(k) ?? null,
    setItem: (k: string, v: string) => void storage.set(k, String(v)),
    removeItem: (k: string) => void storage.delete(k),
    clear: () => void storage.clear(),
    key: (i: number) => [...storage.keys()][i] ?? null,
    get length() {
      return storage.size;
    },
  };
  const noop = (): void => {};
  const win = {
    localStorage: store,
    sessionStorage: store,
    matchMedia: () => ({ matches: false, addListener: noop, removeListener: noop, addEventListener: noop, removeEventListener: noop }),
    addEventListener: noop,
    removeEventListener: noop,
    location: { href: "http://localhost/", origin: "http://localhost", hash: "" },
    setInterval,
    clearInterval,
    setTimeout,
    clearTimeout,
  };
  for (const [k, value] of [["window", win], ["localStorage", store], ["sessionStorage", store]] as const) {
    Object.defineProperty(globalThis, k, { value, configurable: true, writable: true });
  }
};
installBrowserShim();

import { formatUsd } from "../src/cost.ts";
import {
  EVENT_DOMAIN_KEYS,
  WALL_PHASE_KEYS,
  fetchDeliveryScorecard,
  formatSpan,
  normalizeDeliveryScorecard,
  scorecardQuery,
} from "../src/scorecard.ts";
import { setLocale } from "../src/i18n.ts";
const React = await import("react");
const { renderToStaticMarkup } = await import("react-dom/server");
const { DeliveryConservationBody } = await import("../src/components/scorecard/DeliveryConservation.tsx");
const { CoreLinesSection } = await import("../src/components/scorecard/CoreLines.tsx");
const { ScorecardView } = await import("../src/components/scorecard/ScorecardView.tsx");

function rawScope(overrides: Record<string, unknown> = {}): Record<string, unknown> {
  const wall: Record<string, number> = {
    total_ms: 900_000,
    dispatch_setup_ms: 100_000,
    agent_active_and_queue_ms: 400_000,
    reported_to_gated_ms: 150_000,
    gate_fault_backoff_ms: 50_000,
    post_accept_regate_ms: 20_000,
    drift_and_recovery_ms: 30_000,
    post_reject_rework_ms: 80_000,
    reported_to_cancel_ms: 10_000,
    accept_to_land_ms: 40_000,
    other_stage_ms: 15_000,
    unaccounted_ms: 5_000,
  };
  return {
    window_tasks: 20,
    classified_tasks: 18,
    closed_tasks: 16,
    accepted_tasks: 12,
    failed_tasks: 4,
    in_flight_tasks: 2,
    unknown_tasks: 0,
    success_rate: 0.75,
    delivery_p50_ms: 600_000,
    delivery_p95_ms: 1_200_000,
    human_intervention_rate: 0.125,
    ambiguous_intervention_rate: 0.0,
    failure_reasons: { manual_cancel: 1, infra_friction: 3 },
    wall_clock_ms: wall,
    wall_gap_ms: 0,
    compute_ms: {
      agent_completed_exec_ms: 350_000,
      agent_dead_letter_exec_ms: 12_000,
      agent_cancelled_lease_dangle_ms: 45_000,
      gate_completed_exec_ms: 90_000,
      gate_fallback_local_exec_ms: 10_000,
    },
    queue_ms: { agent_queue_ms: 60_000, gate_queue_ms: 40_000 },
    job_counts: { agent_jobs: 25, agent_dead_letter_jobs: 1, agent_cancelled_jobs: 3, gate_jobs: 20, gate_fallback_local_jobs: 1 },
    cost: {
      covered_tasks: 16,
      total_usd: 4.25,
      landed_usd: 3.0,
      cancelled_sunk_usd: 0.5,
      in_flight_usd: 0.25,
      rework_tasks_usd: 0.75,
      total_tokens: 120_000,
    },
    events: {
      agent_quality: { gate_rejected_quality: 5, review_rejected_quality: 1 },
      landing_and_verify_infra: { gate_rejected_landing_infra: 2, gate_conflict: 1, gate_incompatible: 0, gate_stale: 1 },
      controller_and_node_infra: { gate_host_fault: 2, gate_aborted: 1 },
      drift_and_stall: { task_drifted: 1, task_restarted: 1 },
      unclassified: {},
      total: 15,
    },
    unclassified_events: 0,
    actors: { human: 2, system: 9, ambiguous: 0 },
    ...overrides,
  };
}

function rawReport(overrides: Record<string, unknown> = {}): Record<string, unknown> {
  return {
    since_ms: 1_700_000_000_000,
    until_ms: 1_700_060_000_000,
    mission_id: null,
    window_mode: "cohort_created",
    coverage: {
      window_tasks: 20,
      classified_tasks: 18,
      in_flight_tasks: 2,
      unknown_tasks: 0,
      coverage_rate: 0.9,
      target_coverage_rate: 0.95,
      meets_target: false,
      gaps: { in_flight: 2 },
    },
    overall: rawScope(),
    by_task_type: [{ task_type: "gated_objective", ...rawScope({ accepted_tasks: 10, closed_tasks: 14 }) }],
    by_mission: [{ mission_id: 7, title: "Scorecard wiring", accept_mode: "gated", ...rawScope() }],
    activity_window: {
      window_mode: "activity_events",
      events: {
        agent_quality: { gate_rejected_quality: 7 },
        landing_and_verify_infra: {},
        controller_and_node_infra: { gate_aborted: 4 },
        drift_and_stall: {},
        unclassified: { future_event: 1 },
        total: 12,
      },
      compute_ms: { agent_cancelled_lease_dangle_ms: 8_000 },
      queue_ms: {},
      cost: { messages: 40, covered_tasks: 10, total_usd: 6.5, total_tokens: 5000 },
    },
    intent_drift: [],
    signal_limitations: ["Out-of-band PTY keystrokes are not counted."],
    ...overrides,
  };
}

test("normalizeDeliveryScorecard preserves 10-phase wall law, dangle, sunk/rework cost, and 4-domain law", () => {
  const r = normalizeDeliveryScorecard(rawReport());
  const ov = r.overall;
  assert.equal(WALL_PHASE_KEYS.length, 10);
  assert.equal(ov.wall_clock_ms.phases.length, 10);
  assert.equal(ov.wall_clock_ms.total_ms, 900_000);
  assert.equal(ov.wall_clock_ms.accounted_ms, 895_000);
  assert.equal(ov.wall_clock_ms.unaccounted_ms, 5_000);
  assert.equal(ov.wall_clock_ms.law_ok, true);
  assert.equal(ov.wall_law_ok, true);

  // Phase sum + unaccounted != total flags law #1 even when wall_gap_ms is 0.
  const badSum = normalizeDeliveryScorecard(rawReport({
    overall: rawScope({ wall_clock_ms: { ...(rawScope().wall_clock_ms as Record<string, number>), total_ms: 950_000 } }),
  })).overall;
  assert.equal(badSum.wall_clock_ms.law_ok, false);
  assert.equal(badSum.wall_law_ok, false);

  assert.equal(ov.compute_ms.agent_cancelled_lease_dangle_ms, 45_000);
  assert.equal(ov.cost.cancelled_sunk_usd, 0.5);
  assert.equal(ov.cost.rework_tasks_usd, 0.75);
  assert.equal(ov.cost.landed_usd, 3.0);

  assert.deepEqual(EVENT_DOMAIN_KEYS, ["agent_quality", "landing_and_verify_infra", "controller_and_node_infra", "drift_and_stall"]);
  assert.deepEqual(evCounts(ov.events), { domains: [6, 4, 3, 2], classified: 15, unclassified: 0, total: 15, law_ok: true });

  assert.equal(r.coverage.meets_target, false);
  assert.equal(r.coverage.coverage_rate, 0.9);
  assert.equal(r.by_task_type[0].task_type, "gated_objective");
  assert.equal(r.by_task_type[0].accepted_tasks, 10);
  assert.equal(r.by_mission[0].mission_id, 7);
  assert.equal(r.by_mission[0].title, "Scorecard wiring");
  assert.equal(r.activity_window.events.unclassified_count, 1);
  assert.equal(r.activity_window.events.law_ok, true);
  assert.equal(r.activity_window.cost.total_usd, 6.5);
  assert.equal(normalizeDeliveryScorecard(rawReport({
    activity_window: { events: {}, compute_ms: {}, queue_ms: {}, cost: { messages: 0, total_usd: null } },
  })).activity_window.cost.total_usd, null);
  assert.deepEqual(r.signal_limitations, ["Out-of-band PTY keystrokes are not counted."]);
});

function evCounts(ev: ReturnType<typeof normalizeDeliveryScorecard>["overall"]["events"]) {
  return {
    domains: ev.domains.map((d) => d.count),
    classified: ev.classified_count,
    unclassified: ev.unclassified_count,
    total: ev.total,
    law_ok: ev.law_ok,
  };
}

test("conservation flags wall_gap, phase imbalance, and event-domain imbalance independently", () => {
  const wallGap = normalizeDeliveryScorecard(rawReport({
    overall: rawScope({ wall_gap_ms: 12 }),
  })).overall;
  assert.equal(wallGap.wall_clock_ms.law_ok, true);
  assert.equal(wallGap.wall_law_ok, false, "nonzero wall_gap_ms breaks law #1");

  const evImbalance = normalizeDeliveryScorecard(rawReport({
    overall: rawScope({
      events: {
        agent_quality: { gate_rejected_quality: 5 },
        landing_and_verify_infra: {},
        controller_and_node_infra: {},
        drift_and_stall: {},
        unclassified: { weird_kind: 1 },
        total: 9,
      },
      unclassified_events: 1,
    }),
  })).overall;
  assert.equal(evImbalance.events.classified_count, 5);
  assert.equal(evImbalance.events.unclassified_count, 1);
  assert.equal(evImbalance.events.law_ok, false, "5 + 1 != 9 must fail law #2 identity");

  // Malformed / null payload normalizes without throwing or NaN.
  const empty = normalizeDeliveryScorecard(null);
  assert.equal(empty.overall.wall_clock_ms.phases.length, 10);
  assert.equal(empty.overall.events.domains.length, 4);
  assert.equal(empty.overall.cost.total_usd, 0);
  assert.equal(empty.coverage.meets_target, null);
});

test("fetchDeliveryScorecard hits /api/scorecard/delivery with encoded window and mission", async (t) => {
  const urls: string[] = [];
  t.mock.method(globalThis, "fetch", async (input: string | URL | Request) => {
    urls.push(String(input));
    return new Response(JSON.stringify(rawReport()), {
      status: 200,
      headers: { "Content-Type": "application/json" },
    });
  });
  assert.equal(scorecardQuery({ mission: 7, since: "24h" }), "?mission=7&since=24h");
  const ctrl = new AbortController();
  const res = await fetchDeliveryScorecard({ mission: 7, since: "24h" }, ctrl.signal);
  assert.ok(urls[0].endsWith("/api/scorecard/delivery?mission=7&since=24h"), `unexpected url ${urls[0]}`);
  assert.equal(res.overall.cost.rework_tasks_usd, 0.75);
});

test("DeliveryConservationBody renders 10 phases, 4 domains, and explicit cost/dangle metrics", () => {
  const report = normalizeDeliveryScorecard(rawReport());
  try {
    setLocale("zh");
    const zh = renderToStaticMarkup(React.createElement(DeliveryConservationBody, { report }));
    assert.equal((zh.match(/data-testid="delivery-phase-row"/g) ?? []).length, 10);
    assert.equal((zh.match(/data-testid="delivery-domain-row"/g) ?? []).length, 4);
    assert.ok(zh.includes("两条守恒律成立"));
    assert.ok(zh.includes("意图漂移 0"));
    assert.ok(zh.includes("取消租约空转"));
    assert.ok(zh.includes(formatSpan(45_000)));
    assert.ok(zh.includes(formatUsd(0.5)));
    assert.ok(zh.includes(formatUsd(0.75)));
    assert.ok(zh.includes(`落地 ${formatUsd(report.overall.cost.landed_usd)}`));
    assert.ok(!zh.includes(`$${report.overall.cost.landed_usd.toFixed(4)}`));
    assert.ok(zh.includes("代理质量域") && zh.includes("漂移与停滞"));
    assert.ok(zh.includes("低于目标"));
    assert.ok(zh.includes("未归因时长") && zh.includes("未分类") && zh.includes("偏差 0ms"));
    assert.ok(!zh.includes(">unaccounted_ms<") && !zh.includes(">unclassified<") && !zh.includes("wall_gap=0ms"));

    const noActSpend = normalizeDeliveryScorecard(rawReport({
      activity_window: {
        events: { domains: {}, classified_events: 0, unclassified: {}, unclassified_events: 0, total_events: 0, law_ok: true },
        cost: { total_usd: null },
      },
    }));
    const noSpendHtml = renderToStaticMarkup(React.createElement(DeliveryConservationBody, { report: noActSpend }));
    assert.ok(!noSpendHtml.includes("活动窗花费"), "omits empty activity spend placeholder when total_usd is null");

    setLocale("en");
    const en = renderToStaticMarkup(React.createElement(DeliveryConservationBody, { report }));
    assert.ok(en.includes("Both laws hold"));
    assert.ok(en.includes("Cancelled sunk cost") && en.includes("Rework task spend"));

    // Broken law + intent drift surfaces alert and metric values.
    const drifted = normalizeDeliveryScorecard(rawReport({
      overall: rawScope({ wall_gap_ms: 250 }),
      intent_drift: [{
        node_id: "delivery-conservation",
        witness_id: "c_wall_gap_zero",
        metric: "wall_gap_ms",
        observed: 250,
        max_violation: 0,
        claim: "Wall-clock phase accounting must conserve",
      }],
    }));
    const badHtml = renderToStaticMarkup(React.createElement(DeliveryConservationBody, { report: drifted }));
    assert.ok(badHtml.includes("wall_gap=250ms") && badHtml.includes("wall_gap_ms: 250 &gt; 0"));
  } finally {
    setLocale("en");
  }
});

test("ScorecardView defaults to 交付与守恒 tab; A/B 演进与核心线 tab expands CoreLines by default", () => {
  try {
    setLocale("zh");
    const home = renderToStaticMarkup(React.createElement(ScorecardView, { missions: null, health: null }));
    assert.ok(home.includes('data-scorecard-tab="delivery"') && home.includes('data-scorecard-tab="ab"'));
    assert.match(home, /data-scorecard-tab="delivery"[^>]*aria-selected="true"/);
    assert.match(home, /data-scorecard-tab="ab"[^>]*aria-selected="false"/);
    assert.ok(home.includes('id="scorecard-panel-delivery"'));
    assert.ok(!home.includes('id="scorecard-panel-ab"'));
    assert.ok(home.includes("交付与守恒") && home.includes("A/B 演进与核心线"));

    const ab = renderToStaticMarkup(
      React.createElement(ScorecardView, { missions: null, health: null, initialTab: "ab" }),
    );
    assert.match(ab, /data-scorecard-tab="ab"[^>]*aria-selected="true"/);
    assert.ok(!ab.includes('id="scorecard-panel-delivery"'));
    assert.ok(ab.includes('id="scorecard-panel-ab"'));
    assert.ok(ab.includes("<details open="), "CoreLines details must be open by default on A/B tab");

    const deepLinked = renderToStaticMarkup(
      React.createElement(ScorecardView, { missions: null, health: null, initialFeatureId: "cap-web-scorecard-cost" }),
    );
    assert.match(deepLinked, /data-scorecard-tab="ab"[^>]*aria-selected="true"/);

    const defaultFold = renderToStaticMarkup(React.createElement(CoreLinesSection));
    assert.ok(!defaultFold.includes("<details open"), "CoreLinesSection without defaultOpen stays collapsed");
  } finally {
    setLocale("en");
  }
});
