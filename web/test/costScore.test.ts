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

test("evaluation pillars parse full payload including nullable metrics and local quotas", () => {
  const cat = G.normalizeGrading({
    presets: [],
    evaluation: {
      system_score: {
        overall_score: 76,
        grade: "degraded",
        clean_pass_score: 82,
        interactive_sla_score: 67,
        evidence_coverage_score: 80,
        pool_readiness_score: 100,
      },
      pillars: {
        performance: {
          samples: 24,
          waterfall: {
            queue: { p50_secs: 4.5, p90_secs: 18 },
            prep: { p50_secs: 8, p90_secs: 20 },
            exec: { p50_secs: 60.5, p90_secs: 190 },
            verify: { p50_secs: 27, p90_secs: 52 },
          },
          total_p50_secs: 100,
          total_p90_secs: 280,
          dominant_stage: "exec",
          dominant_share_pct: 60.5,
          score: 74,
          ceiling_target: {
            stage: "exec",
            current_p90_secs: 190,
            target_p90_secs: 120,
            label: "Trim L2 exec p90 from 190s to 120s",
          },
        },
        stability: {
          clean_first_pass_pct: 83.3,
          infra_friction_tax_bps: 425,
          friction_incidents_24h: 2,
          healthy_nodes: 3,
          total_nodes: 4,
          active_host_fault_strikes: 1,
          drifted_presets: 1,
          score: 70,
        },
        resource: {
          goodput_pct: 79.2,
          l3_overspend_pct: 12.5,
          fleet_cpu_pct: null,
          fleet_mem_used_pct: 61.8,
          local_quotas: [
            {
              account_fp: "fp-a1",
              account_label: "acct-main",
              engine: "claude",
              profile: "max",
              family: "opus",
              remaining_pct: 42.5,
              reset_at_ms: 1798550000000,
            },
            {
              account_fp: null,
              account_label: null,
              engine: "codex",
              profile: "work",
              family: null,
              remaining_pct: null,
              reset_at_ms: null,
            },
            { bad: true },
          ],
          quota_headroom_pct: 42.5,
          near_expiry_unused_buckets: 3,
          score: 84,
        },
        rsi_mode: "floor_raising",
        weakest_pillar: "stability",
      },
    },
  });
  const p = cat.evaluation?.pillars;
  assert.ok(p);
  assert.equal(p.rsi_mode, "floor_raising");
  assert.equal(p.weakest_pillar, "stability");
  assert.equal(p.performance.samples, 24);
  assert.deepEqual(p.performance.waterfall.queue, { p50_secs: 4.5, p90_secs: 18 });
  assert.deepEqual(p.performance.waterfall.exec, { p50_secs: 60.5, p90_secs: 190 });
  assert.equal(p.performance.total_p50_secs, 100);
  assert.equal(p.performance.total_p90_secs, 280);
  assert.equal(p.performance.dominant_stage, "exec");
  assert.equal(p.performance.dominant_share_pct, 60.5);
  assert.equal(p.performance.score, 74);
  assert.deepEqual(p.performance.ceiling_target, {
    stage: "exec",
    current_p90_secs: 190,
    target_p90_secs: 120,
    label: "Trim L2 exec p90 from 190s to 120s",
  });
  assert.deepEqual(p.stability, {
    clean_first_pass_pct: 83.3,
    infra_friction_tax_bps: 425,
    friction_incidents_24h: 2,
    healthy_nodes: 3,
    total_nodes: 4,
    active_host_fault_strikes: 1,
    drifted_presets: 1,
    score: 70,
  });
  assert.equal(p.resource.goodput_pct, 79.2);
  assert.equal(p.resource.l3_overspend_pct, 12.5);
  assert.equal(p.resource.fleet_cpu_pct, null);
  assert.equal(p.resource.fleet_mem_used_pct, 61.8);
  assert.equal(p.resource.quota_headroom_pct, 42.5);
  assert.equal(p.resource.near_expiry_unused_buckets, 3);
  assert.equal(p.resource.score, 84);
  assert.deepEqual(p.resource.local_quotas, [
    {
      account_fp: "fp-a1",
      account_label: "acct-main",
      engine: "claude",
      profile: "max",
      family: "opus",
      remaining_pct: 42.5,
      reset_at_ms: 1798550000000,
    },
    {
      account_fp: "",
      account_label: "",
      engine: "codex",
      profile: "work",
      family: "",
      remaining_pct: null,
      reset_at_ms: null,
    },
  ]);

  const ceilCat = G.normalizeGrading({
    presets: [],
    evaluation: {
      system_score: { overall_score: 91, grade: "healthy", clean_pass_score: 93, interactive_sla_score: 100, evidence_coverage_score: 90, pool_readiness_score: 100 },
      pillars: {
        performance: { samples: 12, waterfall: { queue: { p50_secs: 1, p90_secs: 2 }, prep: { p50_secs: 2, p90_secs: 4 }, exec: { p50_secs: 30, p90_secs: 50 }, verify: { p50_secs: 10, p90_secs: 20 } }, total_p50_secs: 43, total_p90_secs: 76, dominant_stage: "exec", dominant_share_pct: 69.8, score: 90, ceiling_target: null },
        stability: { clean_first_pass_pct: 95, infra_friction_tax_bps: 0, friction_incidents_24h: 0, healthy_nodes: 4, total_nodes: 4, active_host_fault_strikes: 0, drifted_presets: 0, score: 94 },
        resource: { goodput_pct: 96, l3_overspend_pct: 0, fleet_cpu_pct: 35.2, fleet_mem_used_pct: null, local_quotas: [], quota_headroom_pct: 80, near_expiry_unused_buckets: 0, score: 92 },
        rsi_mode: "ceiling_raising",
        weakest_pillar: "performance",
      },
    },
  });
  assert.equal(ceilCat.evaluation?.pillars?.rsi_mode, "ceiling_raising");
  assert.equal(ceilCat.evaluation?.pillars?.weakest_pillar, "performance");
  assert.equal(ceilCat.evaluation?.pillars?.performance.ceiling_target, null);
  assert.equal(ceilCat.evaluation?.pillars?.resource.fleet_cpu_pct, 35.2);
  assert.equal(ceilCat.evaluation?.pillars?.resource.fleet_mem_used_pct, null);
});

test("missing, partial, or wrong-typed evaluation pillars yield undefined without throwing", () => {
  const base = {
    overall_score: 80,
    grade: "healthy",
    clean_pass_score: 85,
    interactive_sla_score: 100,
    evidence_coverage_score: 70,
    pool_readiness_score: 100,
  };
  for (const badPillars of [
    undefined,
    null,
    "oops",
    42,
    [],
    {},
    { rsi_mode: "floor_raising", weakest_pillar: "performance" },
    { performance: {}, stability: {}, resource: {}, rsi_mode: "invalid", weakest_pillar: "performance" },
    { performance: {}, stability: {}, resource: {}, rsi_mode: "floor_raising", weakest_pillar: "unknown" },
    { performance: "bad", stability: {}, resource: {}, rsi_mode: "floor_raising", weakest_pillar: "stability" },
    { performance: {}, stability: null, resource: {}, rsi_mode: "floor_raising", weakest_pillar: "resource" },
    { performance: { samples: 1 }, stability: {}, resource: {}, rsi_mode: "floor_raising", weakest_pillar: "performance" },
  ]) {
    const cat = G.normalizeGrading({
      presets: [],
      evaluation: { system_score: base, ...(badPillars !== undefined ? { pillars: badPillars } : {}) },
    });
    assert.equal(cat.evaluation?.system_score.overall_score, 80);
    assert.equal(cat.evaluation?.pillars, undefined);
  }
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

test("evaluator v2.1 funnel, attribution, counterfactual, proof_chain and calibration normalize cleanly", () => {
  const cat = G.normalizeGrading({
    presets: [],
    evaluation: {
      system_score: {
        overall_score: 82,
        grade: "healthy",
        clean_pass_score: 88,
        interactive_sla_score: 67,
        evidence_coverage_score: 80,
        pool_readiness_score: 100,
      },
      pillars: {
        performance: {
          samples: 10,
          waterfall: {
            queue: { p50_secs: 10, p90_secs: 20 },
            prep: { p50_secs: 15, p90_secs: 15 },
            exec: { p50_secs: 200, p90_secs: 300 },
            verify: { p50_secs: 120, p90_secs: 265 },
          },
          total_p50_secs: 345,
          total_p90_secs: 600,
          dominant_stage: "exec",
          dominant_share_pct: 58,
          score: 36,
          ceiling_target: null,
          calibration: {
            curve: "hyperbolic_v2",
            difficulty: "l2",
            urgency: "interactive",
            non_gate_secs: 335,
            gate_wait_p90_secs: 20,
            gate_exec_p90_secs: 245,
            effective_p90_secs: 543,
            comfort_p90_secs: 180,
            half_scale_secs: 200,
          },
        },
        stability: { clean_first_pass_pct: 90, infra_friction_tax_bps: 0, friction_incidents_24h: 0, healthy_nodes: 2, total_nodes: 2, active_host_fault_strikes: 0, drifted_presets: 0, score: 100 },
        resource: { goodput_pct: 90, l3_overspend_pct: 0, fleet_cpu_pct: 20, fleet_mem_used_pct: 40, local_quotas: [], quota_headroom_pct: 80, near_expiry_unused_buckets: 0, score: 88 },
        rsi_mode: "floor_raising",
        weakest_pillar: "performance",
      },
      funnel: {
        window_since_ms: 1797000000000,
        sample_tasks: 10,
        queue_wait_s: { p50_secs: 10, p95_secs: 25, p99_secs: 30, n: 10 },
        agent_exec_s: { p50_secs: 180, p95_secs: 320, p99_secs: 350, n: 10 },
        gate_wait_s: { p50_secs: 12, p95_secs: 20, p99_secs: 22, n: 10 },
        gate_exec_s: { p50_secs: 110, p95_secs: 245, p99_secs: 260, n: 10 },
        land_lag_s: { p50_secs: 5, p95_secs: 8, p99_secs: 9, n: 10 },
        total_cycle_s: { p50_secs: 317, p95_secs: 618, p99_secs: 671, n: 10 },
      },
      attribution: {
        window_since_ms: 1797000000000,
        gate_aborts: { total: 2, wasted_secs: 90, by_scenario_exit_code: [{ scenario: "pg-it", exit_code: 1, count: 2, wasted_secs: 90 }] },
        gate_host_faults: { total: 1, wasted_secs: 60, by_reason: [{ reason: "main_red", count: 1, wasted_secs: 60 }] },
        quality_rejections: {
          total: 3,
          wasted_secs: 120,
          by_cause: {
            fmt: { count: 1, wasted_secs: 30 },
            clippy: { count: 0, wasted_secs: null },
            tsc: { count: 0, wasted_secs: null },
            test: { count: 2, wasted_secs: 90 },
            merge_conflict: { count: 0, wasted_secs: null },
            other: { count: 0, wasted_secs: null },
          },
        },
        rework_ratio: 0.375,
        rework_revisions: 3,
        landed_tasks: 8,
        first_pass_landed_tasks: 5,
        first_pass_land_rate_bps: 6250,
      },
      counterfactual: {
        min_evidence_samples: 5,
        rows_total: 2,
        truncated: false,
        rows: [
          {
            preset_id: "fast-l2",
            difficulty: "l2",
            judged_samples: 8,
            clean_first_pass_bps: 8750,
            post_revise_land_bps: 10000,
            revised_samples: 1,
            post_revise_landed_samples: 1,
            p80_duration_secs: 240,
            cash_micro_usd_per_landed: 12500,
            tokens_per_landed: 188000,
            landed_tasks: 8,
            canary_samples: 8,
            canary_min_samples: 5,
            canary_progress: "8/5",
            evidence_sufficient: true,
            eligible: true,
            eligible_empirical: true,
            cost_regret_micro_usd: 0,
            latency_regret_secs: 0,
          },
          { bad: true },
        ],
        best_eligible: {
          l2: {
            cost_preset_id: "fast-l2",
            cash_micro_usd_per_landed: 12500,
            latency_preset_id: "fast-l2",
            p80_duration_secs: 240,
          },
          __proto__: { cost_preset_id: "evil" },
        },
      },
      proof_chain: {
        cairn_kernels_verified: 14,
        cairn_kernels_total: 14,
        cairn_verified_ok: true,
        feature_truth_counts: { undefined: 0, unproven: 1, verified: 12, live: 40, unverified_live_drift: 0 },
        feature_missions: 3,
        main_green_ratio_bps: 9500,
        gate_verdicts_total: 20,
        main_red_gate_events: 1,
        baseline_ttl_state: "fresh",
      },
    },
  });
  const ev = cat.evaluation;
  assert.ok(ev);
  assert.deepEqual(ev.pillars?.performance.calibration, {
    curve: "hyperbolic_v2",
    difficulty: "l2",
    urgency: "interactive",
    non_gate_secs: 335,
    gate_wait_p90_secs: 20,
    gate_exec_p90_secs: 245,
    effective_p90_secs: 543,
    comfort_p90_secs: 180,
    half_scale_secs: 200,
  });
  assert.equal(ev.funnel?.sample_tasks, 10);
  assert.equal(ev.funnel?.gate_wait_s.p50_secs, 12);
  assert.equal(ev.funnel?.gate_exec_s.p95_secs, 245);
  assert.equal(ev.attribution?.first_pass_land_rate_bps, 6250);
  assert.equal(ev.attribution?.rework_ratio, 0.375);
  assert.equal(ev.attribution?.quality_rejections.by_cause.test.count, 2);
  assert.equal(ev.attribution?.gate_aborts.by_scenario_exit_code[0]?.scenario, "pg-it");
  assert.equal(ev.attribution?.gate_host_faults.by_reason[0]?.reason, "main_red");
  assert.equal(ev.counterfactual?.rows.length, 1);
  assert.equal(ev.counterfactual?.rows[0]?.preset_id, "fast-l2");
  assert.equal(ev.counterfactual?.best_eligible.l2?.cost_preset_id, "fast-l2");
  assert.equal(ev.counterfactual?.best_eligible.l1, undefined);
  assert.equal(ev.proof_chain?.cairn_verified_ok, true);
  assert.equal(ev.proof_chain?.cairn_kernels_verified, 14);
  assert.equal(ev.proof_chain?.feature_truth_counts?.live, 40);
  assert.equal(ev.proof_chain?.baseline_ttl_state, "fresh");

  const bare = G.normalizeGrading({
    presets: [],
    evaluation: {
      system_score: { overall_score: 50, grade: "cold_start", clean_pass_score: null, interactive_sla_score: 0, evidence_coverage_score: 0, pool_readiness_score: 0 },
      funnel: null,
      attribution: "bad",
      counterfactual: 42,
      proof_chain: [],
    },
  });
  assert.equal(bare.evaluation?.funnel, undefined);
  assert.equal(bare.evaluation?.attribution, undefined);
  assert.equal(bare.evaluation?.counterfactual, undefined);
  assert.equal(bare.evaluation?.proof_chain, undefined);
});

test("evaluation missions_summary normalizes valid, missing, and malformed entries", () => {
  const score = { overall_score: 75, grade: "degraded", clean_pass_score: 80, interactive_sla_score: 67, evidence_coverage_score: 60, pool_readiness_score: 100 };
  const rich = G.normalizeGrading({
    presets: [],
    evaluation: {
      system_score: score,
      missions_summary: [
        { mission_id: 1, repo: "spawn.git", landed: 12, first_pass_bps: 7500, gate_wait_p50: 18.5, active_tasks: 3 },
        { mission_id: 2, repo: "game-10001.git", landed: 4, first_pass_bps: 10000, gate_wait_p50: 9, active_tasks: 0 },
        { mission_id: 3, repo: "   ", landed: 0, first_pass_bps: null, gate_wait_p50: null, active_tasks: 0 },
        { mission_id: 4, repo: "bad-metrics", landed: -2, first_pass_bps: -10, gate_wait_p50: "nope", active_tasks: "x" },
        { mission_id: "5", repo: "skip-string-id" },
        { mission_id: 1.5, repo: "skip-float-id" },
        { mission_id: -1, repo: "skip-neg-id" },
        null,
        "bad-entry",
      ],
    },
  });
  assert.deepEqual(rich.evaluation?.missions_summary, [
    { mission_id: 1, repo: "spawn.git", landed: 12, first_pass_bps: 7500, gate_wait_p50: 18.5, active_tasks: 3 },
    { mission_id: 2, repo: "game-10001.git", landed: 4, first_pass_bps: 10000, gate_wait_p50: 9, active_tasks: 0 },
    { mission_id: 3, repo: "mission-3", landed: 0, first_pass_bps: null, gate_wait_p50: null, active_tasks: 0 },
    { mission_id: 4, repo: "bad-metrics", landed: 0, first_pass_bps: null, gate_wait_p50: null, active_tasks: 0 },
  ]);

  for (const bad of [undefined, null, "bad", {}, 42]) {
    const oldPayload = G.normalizeGrading({
      presets: [],
      evaluation: { system_score: score, ...(bad !== undefined ? { missions_summary: bad } : {}) },
    });
    assert.deepEqual(oldPayload.evaluation?.missions_summary, []);
  }
});
