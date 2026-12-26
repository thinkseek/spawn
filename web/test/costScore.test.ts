// Cost, scorecard, grading, resources, and master contracts.
import assert from "node:assert/strict";
import { test } from "node:test";
import * as R from "../src/resources.ts";
import * as G from "../src/grading.ts";
import * as S from "../src/scorecardFormat.ts";
import * as SC from "../src/scorecard.ts";
import * as C from "../src/cost.ts";
import * as M from "../src/master.ts";

test("scorecard decimal/cost/title formatting", () => {
  assert.equal(S.formatDecimal(1.2345), "1.235");
  assert.equal(S.formatDecimal(1, null), "1");
  assert.equal(S.formatCost(1.234), "1");
  assert.equal(S.formatCost(null), "—");
  assert.match(S.modelCostTitle("m", 1_463_163_060, 209_023_294), /1,463,163,060/);
  assert.match(S.modelCostText(1_000_000, 500_000), /1/);
  assert.equal(S.tileNote("unknown_key", {} as never, "en"), null);
  const tr = SC.normalizeTrust({
    value: 0.729,
    n: 4,
    enough: true,
    trend: "better",
    previous: 0.6,
    pillars: {
      completion: { weight: 35, value: 0.75, passed: 3, total: 4 },
      clean_first_pass: { weight: 25, value: 0.667, passed: 2, total: 3 },
      hands_off: { weight: 20, value: 0.75, interventions: 1, landed: 3 },
      verification: { weight: 20, value: 0.75, passed: 3, total: 4, rolling_7d: true },
    },
  });
  assert.equal(tr.value, 0.729);
  assert.equal(tr.pillars.verification.rolling_7d, true);
});

test("cost usd/token/row formatting", () => {
  assert.equal(C.formatUsd(0.0001), "<$0.01");
  assert.equal(C.formatUsd(5), "$5.00");
  assert.equal(C.formatTokens(12_345), "12,345");
  const lines = C.rowLines({
    key: "k1",
    label: "model-a",
    usd: 1.5,
    tokens: 1000,
    unpriced_tokens: 0,
    calls: 2,
  } as never);
  assert.equal(lines.first.label, "model-a");
  assert.equal(lines.first.usd, 1.5);
  assert.equal(C.TOP_ROWS, 10);
});

test("grading vocab/normalizers/money/tier grouping", () => {
  assert.ok(G.ROUTING_POLICIES.length >= 1);
  assert.equal(G.normalizeSkillGrade("L3"), "l3");
  assert.equal(G.normalizeSkillGrade("nope"), null);
  assert.equal(G.normalizeTierRole("mainline"), "mainline");
  assert.equal(G.normalizeTierRole("nope"), null);
  assert.equal(G.normalizeGrading(null).presets.length, 0);
  assert.equal(G.formatMicroUsd(1234), "$0.0012");
  assert.equal(G.formatBpsPercent(123), "1.2%");
  assert.equal(G.gradeTone("l3"), "purple");
  assert.equal(G.gradeTone("l2"), "info");
  assert.equal(G.gradeTone(null), "neutral");
  assert.equal(G.presetStateTone("active"), "success");
  assert.equal(G.presetStateTone("demoted"), "warning");
  assert.ok(Array.isArray(G.groupByTopDownTier([])));
  assert.equal(G.taskGradingSummary({} as never), null);
  const evCat = G.normalizeGrading({
    presets: [],
    evaluation: {
      router_name: "EffectFirstRouter",
      system_score: {
        overall_score: 88,
        grade: "healthy",
        clean_pass_score: 92,
        interactive_sla_score: 100,
        evidence_coverage_score: 75,
        pool_readiness_score: 100,
      },
      model_harness_leaderboard: [
        {
          preset_id: "fast-cc",
          harness: "claude",
          model: "ds-ufast",
          state: "active",
          routing_grade: "l2",
          judged_samples: 10,
          clean_pass_bps: 9600,
          timeout_samples: 0,
          rework_samples: 0,
          p80_exec_secs: 65,
          evidence_sufficient: true,
          recommended_fit: "interactive_fast",
        },
      ],
      scenario_matrix: [
        {
          difficulty: "l2",
          urgency: "interactive",
          selected_preset_id: "fast-cc",
          harness: "claude",
          model: "ds-ufast",
          clean_pass_bps: 9600,
          expected_secs: 90,
          sla_secs: 420,
          within_sla: true,
          effect_loss: 88500,
          evidence_mode: "empirical",
          why: "EffectFirstRouter (auto)",
        },
      ],
      rsi_diagnostics: [],
    },
  });
  assert.equal(evCat.evaluation?.system_score.overall_score, 88);
  assert.equal(evCat.evaluation?.model_harness_leaderboard[0]?.recommended_fit, "interactive_fast");
  assert.equal(evCat.evaluation?.scenario_matrix[0]?.urgency, "interactive");
  assert.equal(SC.DIMENSION_INFO.autonomy.label.zh, "人工介入率");
});

test("resources memory and storage formatting", () => {
  assert.ok(R.MEMORY_WARN_BYTES > 0);
  assert.equal(R.storageSize(1_048_576), "1.0 MB");
  assert.equal(R.storageSize(null), "—");
  assert.equal(R.normalizeMemory(null), null);
});

test("master modes, body and verdict ADT", () => {
  assert.deepEqual([...M.MASTER_MODES], ["auto", "steer", "queue", "restart"]);
  assert.equal(M.MASTER_URL, "/api/master/message");
  assert.equal(M.isMode("auto"), true);
  assert.equal(M.isMode("nope"), false);
  assert.ok(M.modeText("auto", "en").label.length > 0);
  assert.equal(M.expired("auto", 1000, 2000), false);
  const ok = M.masterVerdict(200, { command_id: "c1" });
  assert.ok(ok.state === "accepted" || ok.state === "retry");
  assert.equal(M.masterVerdict(409, {}).state, "refused");
  const body = M.masterBody("hello", "auto", "k-1", null);
  assert.equal(body.text, "hello");
  assert.equal(body.mode, "auto");
});
