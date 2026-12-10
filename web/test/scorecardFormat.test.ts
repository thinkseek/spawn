import assert from "node:assert/strict";
import { test } from "node:test";

import { localDateTime } from "../src/format.ts";
import {
  formatCost,
  formatDecimal,
  modelCostText,
  ownerRunsNote,
  ownerRunsTileNote,
  reportToLiveText,
  tileNote,
  undecidedText,
} from "../src/scorecardFormat.ts";
import {
  emptySystemFriction,
  formatSeconds,
  frictionBucketLabel,
  frictionBucketText,
  hasSystemFriction,
  normalizeSystemFriction,
  systemFrictionText,
} from "../src/systemFriction.ts";

// GitHub #16 item 3: tokens per landing were shown with no decimals, so a
// positive cost below half a token read "0".
test("a positive cost never reads as zero", () => {
  assert.equal(formatCost(0.333), "0.333");
  assert.equal(formatCost(0.5), "0.5");
  assert.equal(formatCost(0.999), "0.999");
  // Below the three decimals the server rounds to, still not "0".
  assert.equal(formatCost(0.0004), "<0.001");
  assert.equal(formatCost(0.9996), "1");
});

test("zero is zero and a token or more is whole tokens", () => {
  assert.equal(formatCost(0), "0");
  assert.equal(formatCost(1), "1");
  assert.equal(formatCost(1.4), "1");
  assert.equal(formatCost(2033.333), "2,033");
  assert.equal(formatCost(null), "—");
  assert.equal(formatCost(Number.NaN), "—");
});

test("a model's cost line keeps a small cost per landing", () => {
  assert.equal(modelCostText(1, 0.333), "1 tokens · 0.333 per landing");
  assert.equal(modelCostText(6100, 2033.333), "6.1K tokens · 2.0K per landing");
  assert.equal(modelCostText(1_463_163_060, 999.6), "1.5B tokens · 1,000 per landing");
  assert.equal(modelCostText(485_321_042, 26_129_000), "485M tokens · 26M per landing");
  // rev-h n1: the boundary: exactly 1,000 per landing is compact, 999 is not.
  assert.equal(modelCostText(5_000, 1_000), "5.0K tokens · 1.0K per landing");
  assert.equal(modelCostText(5_000, 999), "5.0K tokens · 999 per landing");
  assert.equal(modelCostText(0, 0), "0 tokens · 0 per landing");
  assert.equal(modelCostText(5, null), "5 tokens · — per landing");
});

test("a decimal is grouped with at most the digits asked", () => {
  assert.equal(formatDecimal(2033.3333), "2,033.333");
  assert.equal(formatDecimal(2033.333, 0), "2,033");
  assert.equal(formatDecimal(null), "—");
});

// Objective 067: how much gate time decided nothing.
const MIN = 60_000;
const HOUR = 60 * MIN;

test("undecidedText says how much of the gate time decided nothing, and of how much", () => {
  // rsi/scenarios/067.sh: 65 min over six runs, 35 of them undecided.
  assert.equal(
    undecidedText({ total_ms: 65 * MIN, undecided_ms: 35 * MIN }),
    "35m of 1.1 h gate time decided nothing (54%)",
  );
  assert.equal(
    undecidedText({ total_ms: 10 * HOUR, undecided_ms: 1.5 * HOUR }),
    "1.5 h of 10.0 h gate time decided nothing (15%)",
  );
  // Minutes under an hour, whole; hours from one.
  assert.equal(undecidedText({ total_ms: 40 * MIN, undecided_ms: 0 }), "0m of 40m gate time decided nothing (0%)");
  assert.equal(undecidedText({ total_ms: HOUR, undecided_ms: HOUR }), "1.0 h of 1.0 h gate time decided nothing (100%)");
  assert.equal(
    undecidedText({ total_ms: 3 * HOUR, undecided_ms: MIN / 3 }),
    "0m of 3.0 h gate time decided nothing (0%)",
  );
  // No gate time: nothing to say.
  assert.equal(undecidedText({ total_ms: 0, undecided_ms: 0 }), null);
  assert.equal(undecidedText({}), null);
  assert.equal(undecidedText(null), null);
  assert.equal(undecidedText(undefined), null);
  // An older server's answer has no parts.
  assert.equal(undecidedText({ total_ms: "x", undecided_ms: 5 }), null);
});

test("the Scorecard page's gate time tile, the fleet's and each mission's, shows the undecided line", () => {
  // The fleet's and mission 1's gate_time as /api/scorecard gives them.
  const fleet = { value: 600_000, n: 7, runs: 7, total_ms: 70 * MIN, undecided_ms: 35 * MIN, undecided_runs: 3 };
  const mission = { value: 600_000, n: 6, runs: 6, total_ms: 65 * MIN, undecided_ms: 35 * MIN, undecided_runs: 3 };
  assert.equal(tileNote("gate_time", fleet), "35m of 1.2 h gate time decided nothing (50%)");
  assert.equal(tileNote("gate_time", mission), "35m of 1.1 h gate time decided nothing (54%)");
  // A mission with no gate run shows no line; no other tile has one.
  assert.equal(tileNote("gate_time", { ...mission, runs: 0, total_ms: 0, undecided_ms: 0 }), null);
  assert.equal(tileNote("cost", { ...fleet, gate_ms: 70 * MIN } as never), null);
  assert.equal(tileNote("throughput", fleet), null);
});

// Objective 076: from when the owner's judgings are counted.
test("ownerRunsNote says from when the owner's judgings count, and nothing once the window starts after", () => {
  const from = Date.UTC(2026, 10, 11, 19, 48, 0);
  const weekBefore = from - 7 * 24 * HOUR;
  assert.equal(
    ownerRunsNote(weekBefore, from),
    `Owner judgings counted from ${localDateTime(from)} only: earlier ones carry no gate time.`,
  );
  assert.equal(ownerRunsNote(from - 1, from), `Owner judgings counted from ${localDateTime(from)} only: earlier ones carry no gate time.`);
  assert.equal(ownerRunsNote(from, from), null, "a window that starts exactly at it");
  assert.equal(ownerRunsNote(from + HOUR, from), null, "a later window");
  assert.equal(ownerRunsNote(weekBefore, null), "Owner judgings not counted yet: none carries a gate time.");
  assert.equal(ownerRunsNote(from + HOUR, null), "Owner judgings not counted yet: none carries a gate time.");
  // A card with no window start reads as one that starts before.
  assert.equal(ownerRunsNote(null, from), `Owner judgings counted from ${localDateTime(from)} only: earlier ones carry no gate time.`);
});

test("the Scorecard page's gate time tile, the fleet's and each mission's, shows the owner-runs note until the window starts after", () => {
  const from = Date.UTC(2026, 10, 11, 19, 48, 0);
  const note = `Owner judgings counted from ${localDateTime(from)} only: earlier ones carry no gate time.`;
  // Every scope's tile reads the card's window and time alike.
  for (const scope of ["fleet", "mission 1", "mission 2"]) {
    assert.equal(ownerRunsTileNote("gate_time", from - 7 * 24 * HOUR, from), note, scope);
  }
  assert.equal(ownerRunsTileNote("gate_time", from + HOUR, from), null, "nothing once the window starts after");
  assert.equal(ownerRunsTileNote("gate_time", from, null), "Owner judgings not counted yet: none carries a gate time.");
  // No other tile has it, and a server that does not say shows none.
  assert.equal(ownerRunsTileNote("cost", from - HOUR, from), null);
  assert.equal(ownerRunsTileNote("throughput", from - HOUR, null), null);
  assert.equal(ownerRunsTileNote("gate_time", from - HOUR, undefined), null);
});

// Objective 081: from a landing's report to the deploy that puts it live.
test("reportToLiveText says the median in hours, the live landings and the ones not live yet", () => {
  // rsi/scenarios/081.sh: 1.0 h over four live landings, one waiting.
  assert.equal(
    reportToLiveText({ value: 3_600_000, p90: 7_200_000, n: 4, not_live: 1 } as never),
    "1.0 h from report to live (4 landings; 1 not live yet)",
  );
  assert.equal(reportToLiveText({ value: 5_400_000, n: 1, not_live: 0 }), "1.5 h from report to live (1 landing)");
  assert.equal(reportToLiveText({ value: 2_880_000, n: 4, not_live: 3 }), "0.8 h from report to live (4 landings; 3 not live yet)");
  assert.equal(reportToLiveText({ value: 36 * 3_600_000, n: 12 }), "36.0 h from report to live (12 landings)");
  // No value (below the minimum), or no dimension (an older server): null.
  assert.equal(reportToLiveText({ value: null, n: 2, not_live: 1 }), null);
  assert.equal(reportToLiveText({}), null);
  assert.equal(reportToLiveText(null), null);
  assert.equal(reportToLiveText(undefined), null);
});

test("the Scorecard page's report-to-live tile shows that line; no other tile does", () => {
  const dimension = { value: 3_600_000, n: 4, not_live: 1 };
  assert.equal(tileNote("report_to_live", dimension as never), "1.0 h from report to live (4 landings; 1 not live yet)");
  assert.equal(tileNote("report_to_live", { value: null, n: 1 } as never), null);
  assert.equal(tileNote("lead_time", dimension as never), null);
});

// Wave 3: the scorecard's tile and window notes follow the page's language;
// English stays the default every assertion above reads.
test("tile and window notes speak Chinese on a zh page, English by default", async () => {
  const { settlingNote } = await import("../src/settling.ts");
  const { tokenReachNote } = await import("../src/tokenReach.ts");
  const gate = { total_ms: 66 * 60_000, undecided_ms: 36 * 60_000 };
  assert.equal(tileNote("gate_time", gate), "36m of 1.1 h gate time decided nothing (55%)");
  assert.equal(tileNote("gate_time", gate, "zh"), "闸门耗时 1.1 h 中有 36m 未得出结论（55%）");
  const live = { value: 3_600_000, n: 4, not_live: 1 } as unknown as Parameters<typeof tileNote>[1];
  assert.equal(tileNote("report_to_live", live, "zh"), "从报告到上线 1.0 h（4 次落地；1 个尚未上线）");
  assert.match(ownerRunsTileNote("gate_time", null, null, "zh") ?? "", /^尚未计入负责人评审/);
  assert.match(settlingNote({ settling: true }, "zh") ?? "", /^仍在结算/);
  assert.match(settlingNote({ settling: true }) ?? "", /^Still settling/);
  assert.match(tokenReachNote({ tokens_short: "window", tokens_from_ms: null }, "zh") ?? "", /^未计入 token/);
});

// Objective 680: the system friction book, decoded and said in words. It is
// the system's own book: a friction never costs the agent its first pass.
test("a system friction book decodes strictly and never guesses a rate", () => {
  assert.deepEqual(normalizeSystemFriction(undefined), emptySystemFriction());
  assert.deepEqual(normalizeSystemFriction("nope"), emptySystemFriction());
  // Counts are whole numbers from zero; an unknown bucket still renders.
  const book = normalizeSystemFriction({
    incidents: 3,
    affected_tasks: 2,
    judged_affected_tasks: 2,
    wasted_secs: 90,
    judged_tasks: 4,
    tax: 0.5,
    top: [
      { bucket: "controller_host_fault", incidents: 2, affected_tasks: 1, wasted_secs: 60 },
      { bucket: "a_bucket_this_build_never_heard_of", incidents: 1, affected_tasks: 1, wasted_secs: 30 },
      null,
      "junk",
    ],
  });
  assert.equal(book.tax, 0.5);
  assert.equal(book.judged_tasks, 4);
  assert.deepEqual(
    book.top.map((total) => total.bucket),
    ["controller_host_fault", "unknown"],
    "a bucket outside this build's vocabulary is kept, labelled unknown",
  );
  assert.equal(book.top[1]?.wasted_secs, 30);

  // No judged task, no rate: null, never a fake 0 %.
  const unjudged = normalizeSystemFriction({ incidents: 1, affected_tasks: 1, judged_tasks: 0, tax: 0.9 });
  assert.equal(unjudged.tax, null, "a rate without a denominator is null");
  // A server's rate is clamped to the unit interval; junk reads as none.
  assert.equal(normalizeSystemFriction({ judged_tasks: 2, tax: 3 }).tax, 1);
  assert.equal(normalizeSystemFriction({ judged_tasks: 2, tax: -1 }).tax, 0);
  assert.equal(normalizeSystemFriction({ judged_tasks: 2, tax: "0.5" }).tax, null);
  assert.equal(normalizeSystemFriction({ incidents: -4, affected_tasks: 1.8 }).incidents, 0);
  assert.equal(normalizeSystemFriction({ affected_tasks: 1.8 }).affected_tasks, 1);
  assert.deepEqual(normalizeSystemFriction({ top: "not a list" }).top, []);

  assert.equal(hasSystemFriction(emptySystemFriction()), false);
  assert.equal(hasSystemFriction(normalizeSystemFriction({ judged_tasks: 1 })), true);
  assert.equal(hasSystemFriction(book), true);
});

test("the friction book's words follow the page's language", () => {
  const book = normalizeSystemFriction({
    incidents: 3,
    affected_tasks: 2,
    judged_affected_tasks: 2,
    wasted_secs: 90,
    judged_tasks: 4,
    tax: 0.5,
    top: [{ bucket: "controller_host_fault", incidents: 2, affected_tasks: 1, wasted_secs: 60 }],
  });
  assert.equal(
    systemFrictionText(book),
    "50% of judged tasks met system friction (2 affected, 1m30s wasted)",
  );
  assert.equal(systemFrictionText(book, "zh"), "判定任务中 50% 遇到系统摩擦（2 个受影响，浪费 1m30s）");
  assert.equal(systemFrictionText(emptySystemFriction(), "zh"), null, "no judged task, no rate");
  assert.equal(
    frictionBucketText(book.top[0]!),
    "2× · 1 task · 1m00s",
  );
  assert.equal(frictionBucketText(book.top[0]!, "zh"), "2 次 · 1 个任务 · 浪费 1m00s");
  assert.equal(frictionBucketText({ bucket: "unknown", incidents: 1, affected_tasks: 2, wasted_secs: 0 }), "1× · 2 tasks · 0s");
  assert.equal(frictionBucketLabel("controller_host_fault"), "Controller host fault");
  assert.equal(frictionBucketLabel("controller_host_fault", "zh"), "控制器主机故障");
  assert.equal(frictionBucketLabel("unknown"), "Other friction");
  assert.equal(frictionBucketLabel("unknown", "zh"), "其他摩擦");
  // Spans are the scorecard's own shape: "40s", "12m30s", "5h00m".
  assert.equal(formatSeconds(40), "40s");
  assert.equal(formatSeconds(59.6), "1m00s");
  assert.equal(formatSeconds(750), "12m30s");
  assert.equal(formatSeconds(18_000), "5h00m");
  assert.equal(formatSeconds(-3), "0s");
  assert.equal(formatSeconds(Number.NaN), "0s");
});
