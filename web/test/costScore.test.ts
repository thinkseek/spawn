// Cost, scorecard, grading, resources, and master contracts.
import assert from "node:assert/strict";
import { test } from "node:test";
import * as R from "../src/resources.ts";
import * as G from "../src/grading.ts";
import * as S from "../src/scorecardFormat.ts";
import * as SC from "../src/scorecard.ts";
import * as C from "../src/cost.ts";
import * as FD from "../src/fleetDecisions.ts";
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
  assert.equal(evCat.evaluation?.loss_attribution, null);
  assert.equal(evCat.evaluation?.model_harness_matrix.length, 0);
  assert.equal(evCat.evaluation?.drift_alerts.length, 0);

  const richEv = G.normalizeGrading({
    presets: [],
    reprobe_interval_secs: 3600,
    evaluation: {
      system_score: { overall_score: 72, grade: "degraded", clean_pass_score: 78, interactive_sla_score: 67, evidence_coverage_score: 60, pool_readiness_score: 100 },
      reprobe_interval_secs: 3600,
      classifier_status: { mode: "auto", effective_method: "llm-two-axis", configured_endpoints: 2, cooling_endpoints: 1, primary_model: "model_api/test" },
      loss_attribution: {
        router_misclassification: 3, router_misclassification_24h: 0,
        router_misclassification_tasks: 3, router_misclassification_tasks_24h: 0,
        model_capability_or_speed: 1, model_capability_or_speed_24h: 0,
        model_capability_or_speed_tasks: 1, model_capability_or_speed_tasks_24h: 0,
        harness_compat: 0, harness_compat_24h: 0,
        harness_compat_tasks: 0, harness_compat_tasks_24h: 0,
        system_friction: 2,
        system_friction_tasks: 1, system_friction_24h: 0, system_friction_tasks_24h: 0, window_since_ms: 1797652853305,
        primary_bottleneck: "router_misclassification",
      },
      model_harness_leaderboard: [{
        preset_id: "fast-cc", harness: "claude", model: "ds-shared", state: "active", routing_grade: "l2",
        judged_samples: 8, clean_pass_bps: 9500, timeout_samples: 0, rework_samples: 0,
        p80_exec_secs: 60, median_exec_secs: 45, median_queue_secs: 5, median_verify_secs: 20, infra_fault_samples: 2,
        by_difficulty: { l2: { judged_samples: 8, clean_pass_bps: 9500, p80_exec_secs: 60 } },
        evidence_sufficient: true, canary_due: true, recommended_fit: "interactive_fast",
      }],
      model_harness_matrix: [{
        model: "ds-shared", best_harness: "claude", best_preset_id: "fast-cc", harness_count: 2,
        clean_pass_gap_bps: 3000, p80_gap_secs: 140, comparison_note: "claude +30.0pp CleanPass, -140s p80 vs pi",
        harnesses: [{ preset_id: "fast-cc", harness: "claude", state: "active", routing_grade: "l2", judged_samples: 8, clean_pass_bps: 9500, timeout_samples: 0, rework_samples: 0, p80_exec_secs: 60, evidence_sufficient: true, recommended_fit: "interactive_fast" }],
      }],
      drift_alerts: [{
        preset_id: "drifted-cc", harness: "claude", model: "m-x", drift_status: "degraded",
        recent_samples: 5, baseline_samples: 6, recent_clean_pass_bps: 4000, baseline_clean_pass_bps: 10000,
        clean_pass_drop_bps: 6000, recent_p80_secs: 400, baseline_p80_secs: 60, p80_ratio_bps: 66666,
        mix_shifted: false, quality_drift: true, latency_drift: true,
      }],
      scenario_matrix: [{
        difficulty: "l1", urgency: "interactive", selected_preset_id: "l3-top", selected_grade: "l3",
        harness: "agy", model: "m-l3", clean_pass_bps: 9167, expected_secs: 490, exec_secs: 259, queue_verify_secs: 193,
        sla_secs: 300, within_sla: false, effect_loss: 1849350, evidence_mode: "empirical", why: "fallback",
      }],
      rsi_diagnostics: [{
        id: "router:misclassification", severity: "high", category: "router_misclassification",
        blame_bucket: "router_misclassification", target: "SemanticAxisClassifier", expected_score_gain: 10,
        finding: "3 step-up reworks", recommended_action: "Enable llm-two-axis", rsi_command: "spawn grade route --llm-classify",
      }],
    },
  });
  assert.equal(richEv.reprobe_interval_secs, 3600);
  assert.equal(richEv.evaluation?.classifier_status?.effective_method, "llm-two-axis");
  assert.equal(richEv.evaluation?.loss_attribution?.router_misclassification_24h, 0);
  assert.equal(richEv.evaluation?.loss_attribution?.model_capability_or_speed_24h, 0);
  assert.equal(richEv.evaluation?.loss_attribution?.harness_compat_24h, 0);
  assert.equal(richEv.evaluation?.loss_attribution?.system_friction_tasks, 1);
  assert.equal(richEv.evaluation?.loss_attribution?.system_friction_24h, 0);
  assert.equal(richEv.evaluation?.model_harness_leaderboard[0]?.canary_due, true);
  assert.equal(richEv.evaluation?.model_harness_leaderboard[0]?.median_exec_secs, 45);
  assert.equal(richEv.evaluation?.model_harness_leaderboard[0]?.infra_fault_samples, 2);
  assert.equal(richEv.evaluation?.model_harness_leaderboard[0]?.by_difficulty.l2?.judged_samples, 8);
  assert.equal(richEv.evaluation?.scenario_matrix[0]?.selected_grade, "l3");
  assert.equal(richEv.evaluation?.scenario_matrix[0]?.exec_secs, 259);
  assert.equal(richEv.evaluation?.loss_attribution?.primary_bottleneck, "router_misclassification");
  assert.equal(richEv.evaluation?.model_harness_matrix[0]?.best_harness, "claude");
  assert.equal(richEv.evaluation?.drift_alerts[0]?.drift_status, "degraded");
  assert.equal(richEv.evaluation?.rsi_diagnostics[0]?.blame_bucket, "router_misclassification");
  assert.equal(richEv.evaluation?.rsi_diagnostics[0]?.expected_score_gain, 10);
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

test("node usage status labels and 4-tier billing split summary", () => {
  assert.equal(C.nodeUsageStatusLabel("reported", "zh"), "已上报");
  assert.equal(C.nodeUsageStatusLabel("stale", "en"), "Stale");
  assert.equal(C.nodeUsageStatusLabel("no_collector", "zh"), "未开启采集");
  assert.equal(C.nodeUsageStatusLabel("unreachable", "en"), "Unreachable");
  const z = { input: 100, output: 20, cache_write: 0, cache_read: 50 };
  const rows = C.billingTiersSummary(
    {
      fixed_subscription: { tokens: z, messages: 2, retail_equiv_usd: 12.5 },
      internal_free: { tokens: z, messages: 3, usd: 0 },
      payg_api: { tokens: z, messages: 1, estimated_usd: 0.75 },
      external_key: { tokens: z, messages: 4, retail_equiv_usd: 5.0 },
      owner_cash_estimated_usd: 0.75,
    },
    "en",
  );
  assert.equal(rows.length, 4);
  assert.equal(rows[0]?.amount, "$0.75");
  assert.equal(rows[1]?.amount, "$12.50");
  assert.equal(rows[2]?.amount, "$0.00");
  assert.equal(rows[3]?.amount, "$5.00");
});

test("cost, scorecard and fleet decisions ignore Object.prototype keys", () => {
  for (const key of ["constructor", "toString", "__proto__", "valueOf"]) {
    const folded = C.fold([0, 2], key, 1, "zh"); assert.ok(folded && folded.text.includes(key) && !folded.text.includes("function"));
    assert.equal(FD.windowWords(key), key); assert.equal(SC.partLabel(key, "zh"), key.replace(/_/g, " "));
    assert.equal(C.reconciliationView({ reconciliation: { summary: { status: key, unreconciled_reasons: [] }, executions: [], documents: [], total: 0 } } as never, "zh")?.status_label, "未对账");
  }
  const decisions = FD.decisionsFromApi({ interventions: { by_kind: JSON.parse('{"__proto__":1,"constructor":2}') } });
  assert.equal(decisions.interventionsByKind?.__proto__, 1); assert.equal(decisions.interventionsByKind?.constructor, 2);
});

test("cost ROI tab hash parser and window selector", () => {
  assert.equal(C.costTabFromHash("#/cost"), "overview");
  assert.equal(C.costTabFromHash("#/cost?tab=roi"), "roi");
  assert.equal(C.costTabFromHash("#/cost?mission=1&tab=roi"), "roi");
  assert.equal(C.costTabFromHash("#/cost?tab=other"), "overview");
  const w7 = { health: { kind: "Healthy" as const }, summary: "7d ok", matched_tokens: 100, threads_analyzed: 5, match_rate_pct: 99, total_merged_prs: 4, free_cheap_tokens: 80, scarce_tokens: 20, ark_weighted_tokens: 10, models: [], directions: [], archetypes: [], marathons: [], gpt62: { total_threads: 0, total_raw_tokens: 0, total_ark_weighted: 0, micro_review_pct: 0, hard_p0_pct: 0, routine_misuse_pct: 0, cases: [] }, model_bench: [], tool_bloat: [], actions: [] };
  const w24 = { ...w7, summary: "24h ok", matched_tokens: 40 };
  const snap: C.CostRoiSnapshot = { generated_at_ms: 1, analyzer_version: "cost-roi-v2", sources: ["n252"], health: { kind: "Healthy" }, summary: "ok", daily_trend: [], window_7d: w7, window_24h: w24 };
  assert.equal(C.costRoiWindow(snap, "24h")?.summary, "24h ok");
  assert.equal(C.costRoiWindow(snap, "7d")?.matched_tokens, 100);
  assert.equal(C.costRoiWindow(null, "7d"), null);
});
