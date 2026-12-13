import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";

import {
  formatBpsPercent,
  formatMicroUsd,
  groupByTopDownTier,
  normalizeGrading,
  presetEngineModelLabel,
  taskGradingSummary,
  tierRoleForGrade,
} from "../src/grading.ts";
import { emptySystemFriction } from "../src/systemFriction.ts";

test("tierRoleForGrade maps top-down tiers cleanly and handles null", () => {
  assert.equal(tierRoleForGrade("l3"), "top-decision");
  assert.equal(tierRoleForGrade("l2"), "mainline");
  assert.equal(tierRoleForGrade("l1"), "mechanical-offload");
  assert.equal(tierRoleForGrade(null), null);
});

test("normalizeGrading handles empty, malformed, and top-down catalog payloads", () => {
  assert.deepEqual(normalizeGrading(null), {
    presets: [],
    profiles: [],
    systemFriction: emptySystemFriction(),
  });
  assert.deepEqual(normalizeGrading({ presets: [null, { engine_label: "agy" }] }), {
    presets: [],
    profiles: [],
    systemFriction: emptySystemFriction(),
  });

  const catalog = normalizeGrading({
    presets: [
      {
        preset_id: "topdown-l3-fable",
        engine_label: "claude",
        model_label: "claude-fable-5-2",
        model_profile: "default",
        execution_profile: "fable-5-2",
        cost_rank: 30,
        state: "active",
        locked_grade: "l3",
        routing_grade: "l3",
        driver: "claude",
        label_only: true,
        tier_role: "top-decision",
        reprobe_due: false,
        window_start_ms: 1000,
      },
      {
        preset_id: "topdown-l2-neon",
        engine_label: "agy",
        model_label: "gemini-pro-orchestrator-neon",
        model_profile: "default",
        execution_profile: "neon-mainline",
        cost_rank: 20,
        state: "active",
        locked_grade: "l2",
        routing_grade: "l2",
        driver: "agy",
        label_only: false,
        // Deliberately omit tier_role & reprobe_due to test client fallback.
      },
      {
        preset_id: "topdown-l1-mechanical",
        engine_label: "claude",
        model_label: "deepseek-v4.1-flash",
        model_profile: "cheap",
        execution_profile: "mechanical-l1",
        cost_rank: 10,
        state: "demoted",
        onboarded_grade: "l2",
        calibrated_grade: "l1",
        routing_grade: "l1",
        reprobe_due: true,
      },
      {
        preset_id: "fresh-unexamined",
        engine_label: "claude",
        model_label: "kimi",
        model_profile: "cheap",
        cost_rank: 5,
        state: "unexamined",
      },
    ],
  });

  assert.equal(catalog.presets.length, 4);
  assert.deepEqual(catalog.profiles, ["cheap", "fable-5-2", "mechanical-l1", "neon-mainline"]);

  const l2 = catalog.presets.find((p) => p.preset_id === "topdown-l2-neon");
  assert.equal(l2?.tier_role, "mainline");
  assert.equal(l2?.reprobe_due, false);
  assert.equal(l2?.driver, "agy");

  const l1 = catalog.presets.find((p) => p.preset_id === "topdown-l1-mechanical");
  assert.equal(l1?.tier_role, "mechanical-offload");
  assert.equal(l1?.reprobe_due, true);

  const groups = groupByTopDownTier(catalog.presets);
  assert.deepEqual(
    groups.map((g) => g.id),
    ["t3", "t2", "t1", "ungraded"],
  );
  assert.equal(groups[0].presets[0].model_label, "claude-fable-5-2");
  assert.equal(groups[1].presets[0].model_label, "gemini-pro-orchestrator-neon");
  assert.equal(groups[2].presets[0].model_label, "deepseek-v4.1-flash");
  assert.equal(groups[3].presets[0].preset_id, "fresh-unexamined");
});

test("tier groups carry data only: which models fill a tier comes from the catalog, not from copy", () => {
  const empty = groupByTopDownTier([]);
  assert.deepEqual(empty, [
    { id: "t3", grade: "l3", tierRole: "top-decision", presets: [] },
    { id: "t2", grade: "l2", tierRole: "mainline", presets: [] },
    { id: "t1", grade: "l1", tierRole: "mechanical-offload", presets: [] },
  ]);
  const sources = [
    readFileSync(new URL("../src/grading.ts", import.meta.url), "utf8"),
    readFileSync(new URL("../src/components/grading/GradingView.tsx", import.meta.url), "utf8"),
  ];
  for (const source of sources) {
    assert.doesNotMatch(source, /fable|gemini|deepseek|kimi|neon/i, "no concrete model name is written into the grading page");
  }
});

test("GradingView tells the three tiers once, in one hierarchy, with each preset's track record", () => {
  const view = readFileSync(new URL("../src/components/grading/GradingView.tsx", import.meta.url), "utf8");
  assert.ok(!view.includes("function TopDownOverview(") && !view.includes("function TierSection("), "the overview and per-tier cards are one view");
  assert.ok(view.includes("function TierHierarchy(") && view.includes("<TierBlock "), "tiers nest their presets");
  assert.ok(view.includes("episodeStatsByPreset(") && view.includes("<PresetStats "), "each preset shows its episode aggregate");
});

test("EpisodeRow is compact: no duplicate state chip, no zero rework, no bare seq, linked ids, truncated list", () => {
  const view = readFileSync(new URL("../src/components/grading/GradingView.tsx", import.meta.url), "utf8");
  const row = view.slice(view.indexOf("function EpisodeRow("));
  assert.ok(row.includes("episode.state !== episode.outcome &&"), "state chip only when it differs from outcome");
  assert.ok(row.includes("episode.rework > 0 &&"), "rework shown only when non-zero");
  assert.doesNotMatch(row, /seq \{/, "no bare event seq is printed");
  assert.ok(row.includes('hashFor({ view: "sessions", detail: episode.session_id })'), "session id links to its session");
  assert.ok(row.includes('`#/missions?mission=${episode.mission_id}`'), "mission id deep-links to its mission");
  const section = view.slice(view.indexOf("function EpisodesTimelineSection("), view.indexOf("function EpisodeRow("));
  assert.ok(section.includes("filtered.slice(0, EPISODE_PREVIEW)") && section.includes("aria-expanded={showAll}"), "list truncates with a show-all toggle");
});

test("groupByTopDownTier sorts active ahead of demoted and omits empty ungraded bucket", () => {
  const catalog = normalizeGrading({
    presets: [
      {
        preset_id: "demoted-l2",
        model_label: "legacy",
        cost_rank: 1,
        state: "demoted",
        calibrated_grade: "l2",
        routing_grade: "l2",
      },
      {
        preset_id: "topdown-l2-neon",
        model_label: "gemini-pro-orchestrator-neon",
        cost_rank: 20,
        state: "active",
        locked_grade: "l2",
        routing_grade: "l2",
      },
    ],
  });

  const groups = groupByTopDownTier(catalog.presets);
  assert.deepEqual(
    groups.map((g) => g.id),
    ["t3", "t2", "t1"],
  );
  assert.deepEqual(
    groups[1].presets.map((p) => p.preset_id),
    ["topdown-l2-neon", "demoted-l2"],
  );
  assert.equal(groups[0].presets.length, 0);
  assert.equal(groups[2].presets.length, 0);
});

test("taskGradingSummary suppresses plain unrouted historical l2 tasks while showing routed, explicit, and stepped-up tasks", () => {
  assert.equal(taskGradingSummary({}), null);
  assert.equal(
    taskGradingSummary({ difficulty: null, preset_id: null, quality_rejections: 0 }),
    null,
  );
  // Historical/unrouted Postgres default: difficulty=2 ('l2'), quality_rejections=0,
  // no preset/first_preset/step-up, MISSION_BOARD fills tier_role='mainline'.
  assert.equal(
    taskGradingSummary({
      difficulty: "l2",
      routed_difficulty: "l2",
      tier_role: "mainline",
      preset_id: null,
      first_preset_id: null,
      quality_rejections: 0,
      engine_label: null,
      model_label: null,
      execution_profile: null,
      rework_step_up: null,
    }),
    null,
  );

  // Explicit unrouted l1 / l3 tasks still render badges.
  const explicitL3 = taskGradingSummary({
    difficulty: "l3",
    routed_difficulty: "l3",
    tier_role: "top-decision",
    preset_id: null,
    quality_rejections: 0,
    rework_step_up: null,
  });
  assert.equal(explicitL3?.difficulty, "l3");
  assert.equal(explicitL3?.routedDifficulty, "l3");
  assert.equal(explicitL3?.steppedUp, false);
  assert.equal(explicitL3?.tierRole, "top-decision");

  const routedL2 = taskGradingSummary({
    difficulty: "l2",
    routed_difficulty: "l2",
    tier_role: "mainline",
    preset_id: "topdown-l2-neon",
    first_preset_id: "topdown-l2-neon",
    quality_rejections: 0,
    engine_label: "agy",
    model_label: "gemini-pro-orchestrator-neon",
    execution_profile: "neon-mainline",
    rework_step_up: null,
  });
  assert.deepEqual(routedL2, {
    difficulty: "l2",
    routedDifficulty: "l2",
    steppedUp: false,
    tierRole: "mainline",
    presetId: "topdown-l2-neon",
    firstPresetId: "topdown-l2-neon",
    rerouted: false,
    qualityRejections: 0,
    engineLabel: "agy",
    modelLabel: "gemini-pro-orchestrator-neon",
    servedModel: null,
    launchEngine: null,
    launchModel: null,
    executionProfile: "neon-mainline",
    reworkStepUp: null,
  });

  const stepped = taskGradingSummary({
    difficulty: "l1",
    routed_difficulty: "l2",
    preset_id: "topdown-l2-neon",
    first_preset_id: "topdown-l1-mechanical",
    tier_role: "mainline",
    quality_rejections: 1,
    engine_label: "agy",
    model_label: "gemini-pro-orchestrator-neon",
    execution_profile: "neon-mainline",
    rework_step_up: {
      quality_rejections: 1,
      from_difficulty: "l1",
      routed_difficulty: "l2",
      stepped_up: true,
      first_preset_id: "topdown-l1-mechanical",
      preset_id: "topdown-l2-neon",
    },
  });
  assert.deepEqual(stepped, {
    difficulty: "l1",
    routedDifficulty: "l2",
    steppedUp: true,
    tierRole: "mainline",
    presetId: "topdown-l2-neon",
    firstPresetId: "topdown-l1-mechanical",
    rerouted: true,
    qualityRejections: 1,
    engineLabel: "agy",
    modelLabel: "gemini-pro-orchestrator-neon",
    servedModel: null,
    launchEngine: null,
    launchModel: null,
    executionProfile: "neon-mainline",
    reworkStepUp: {
      quality_rejections: 1,
      from_difficulty: "l1",
      routed_difficulty: "l2",
      stepped_up: true,
      first_preset_id: "topdown-l1-mechanical",
      preset_id: "topdown-l2-neon",
    },
  });

  // Rework below step-up threshold (e.g. L2 with 1 rejection) shows rework without step-up.
  const reworkedSameTier = taskGradingSummary({
    difficulty: "l2",
    routed_difficulty: "l2",
    tier_role: "mainline",
    preset_id: null,
    quality_rejections: 1,
    rework_step_up: {
      quality_rejections: 1,
      from_difficulty: "l2",
      routed_difficulty: "l2",
      stepped_up: false,
      first_preset_id: null,
      preset_id: null,
    },
  });
  assert.equal(reworkedSameTier?.steppedUp, false);
  assert.equal(reworkedSameTier?.qualityRejections, 1);
});

test("GradingView declutters Episode Replay diagnostics into collapsible disclosure without header overflow", () => {
  const view = readFileSync(new URL("../src/components/grading/GradingView.tsx", import.meta.url), "utf8");
  const tierBlock = view.slice(view.indexOf("function TierBlock("), view.indexOf("function PresetRow("));
  assert.ok(tierBlock.includes("flex min-w-0 flex-wrap items-center"), "TierBlock header wraps grade badge and role");

  const episodeSection = view.slice(view.indexOf("function EpisodesTimelineSection("), view.indexOf("function EpisodeRow("));
  const cardHeaderSlice = episodeSection.slice(
    episodeSection.indexOf("<CardHeader"),
    episodeSection.indexOf("{error && !data", episodeSection.indexOf("<CardHeader")),
  );
  assert.ok(
    !cardHeaderSlice.includes("parity drift") &&
      !cardHeaderSlice.includes("compat skip") &&
      !cardHeaderSlice.includes("review_sync_points") &&
      !cardHeaderSlice.includes("gate_verdicts"),
    "EpisodesTimelineSection CardHeader omits parity drift, compat skip, and review/gate noise",
  );
  assert.ok(
    cardHeaderSlice.includes("flex-wrap"),
    "EpisodesTimelineSection CardHeader meta wraps cleanly",
  );

  const badgeBarStart = episodeSection.indexOf("data.summary.landed");
  const badgeBarEnd = episodeSection.indexOf("data.summary.total_reroutes", badgeBarStart);
  assert.ok(badgeBarStart > 0 && badgeBarEnd > badgeBarStart, "operator outcome badge bar located");
  const badgeBarRegion = episodeSection.slice(Math.max(0, badgeBarStart - 220), badgeBarEnd + 160);
  assert.ok(badgeBarRegion.includes("flex min-w-0 flex-wrap"), "operator badge bar wraps cleanly");
  for (const metric of ["landed", "accepted", "in flight", "rework", "reroutes"]) {
    assert.ok(badgeBarRegion.includes(metric), `operator badge bar shows ${metric}`);
  }
  assert.ok(
    !badgeBarRegion.includes("parity drift") && !badgeBarRegion.includes("compat skip"),
    "parity drift and compat skip are kept out of top operator outcome badges",
  );

  assert.ok(
    episodeSection.includes("const [diagOpen, setDiagOpen] = useState(false)") &&
      episodeSection.includes("aria-expanded={diagOpen}"),
    "Replay diagnostics live inside a collapsed-by-default disclosure toggle",
  );
  const diagSlice = episodeSection.slice(episodeSection.indexOf("aria-expanded={diagOpen}"));
  assert.ok(
    diagSlice.includes("parity drift") && diagSlice.includes("compat skip"),
    "parity drift and compat skip live inside collapsible Replay diagnostics",
  );

  const episodeRowSlice = view.slice(view.indexOf("function EpisodeRow("));
  assert.ok(
    episodeRowSlice.includes("ml-auto flex min-w-0 flex-wrap"),
    "EpisodeRow right-hand metrics wrap cleanly on narrow screens",
  );
});

test("Issue #383: grading presets preserve multi-engine labels without a hardcoded claude fallback", () => {
  const engines = ["claude", "agy", "codex", "gemini", "opencode"] as const;
  const catalog = normalizeGrading({
    presets: [
      ...engines.map((engine, idx) => ({
        preset_id: `preset-${engine}`,
        engine_label: engine,
        model_label: `model-${engine}`,
        driver: engine,
        cost_rank: idx + 1,
        state: "active",
        locked_grade: "l2",
      })),
      {
        preset_id: "driver-only-gemini",
        driver: "gemini",
        model_label: "gemini-2.5-pro",
        state: "active",
        locked_grade: "l3",
      },
      {
        preset_id: "unlabeled-preset",
        model_label: "custom-model",
        state: "demoted",
        calibrated_grade: "l1",
      },
    ],
  });

  for (const engine of engines) {
    const preset = catalog.presets.find((p) => p.preset_id === `preset-${engine}`);
    assert.ok(preset, `preset for ${engine} normalized`);
    assert.equal(preset?.engine_label, engine);
    assert.equal(preset?.driver, engine);
    assert.equal(presetEngineModelLabel(preset!), `${engine}/model-${engine}`);
  }

  const driverOnly = catalog.presets.find((p) => p.preset_id === "driver-only-gemini");
  assert.equal(driverOnly?.engine_label, "gemini", "engine_label falls back to driver, never claude");
  assert.equal(driverOnly?.driver, "gemini");
  assert.equal(presetEngineModelLabel(driverOnly!), "gemini/gemini-2.5-pro");

  const unlabeled = catalog.presets.find((p) => p.preset_id === "unlabeled-preset");
  assert.equal(unlabeled?.engine_label, null, "omitted engine_label stays null");
  assert.equal(unlabeled?.driver, null, "omitted driver stays null");
  assert.equal(presetEngineModelLabel(unlabeled!), "custom-model", "omitted engine renders model_label only");

  const sources = [
    readFileSync(new URL("../src/grading.ts", import.meta.url), "utf8"),
    readFileSync(new URL("../src/components/grading/GradingView.tsx", import.meta.url), "utf8"),
  ];
  for (const source of sources) {
    assert.doesNotMatch(source, /claude/i, "grading layer contains no hardcoded claude reference");
  }
});

test("normalizeGrading parses resource_routing decisions, unknown quota, and isolated counterfactual replay", () => {
  const catalog = normalizeGrading({
    presets: [],
    resource_routing: {
      decisions: {
        l2: {
          "subscription-first": {
            policy: "subscription-first",
            difficulty: "l2",
            routed_difficulty: "l2",
            required_grade: "l2",
            evidence_mode: { mode: "empirical_peer_evidence" },
            selected: {
              candidate_id: "p-sub@n1",
              preset_id: "p-sub",
              engine: "eng-a",
              model_label: "m-sub",
              routing_grade: "l2",
              node_name: "n1",
              billing: { mode: "subscription", pool_id: "pool-1" },
              quota: { status: "unknown", stale_age_secs: 600 },
              estimate: {
                first_pass_bps: 9000,
                expected_passes_bps: 11000,
                time: { queue_secs: 0, prep_secs: 15, exec_secs: 120, verify_secs: 30, expected_rework_secs: 15, total_expected_secs: 180 },
                cost: { per_pass_cash_micro_usd: 0, incremental_cash_micro_usd: 0, subscription_opportunity_micro_usd: 82500, auto_objective_micro_usd: 262500 },
              },
              reasons: ["subscription pool pool-1: $0.00 incremental cash"],
            },
            alternatives: [
              {
                candidate_id: "p-paid@n1",
                preset_id: "p-paid",
                engine: "eng-b",
                model_label: "m-paid",
                routing_grade: "l2",
                node_name: "n1",
                billing: { mode: "pay_per_use" },
                quota: { status: "not_applicable" },
                estimate: {
                  first_pass_bps: 8800,
                  expected_passes_bps: 11200,
                  time: { queue_secs: 0, prep_secs: 15, exec_secs: 100, verify_secs: 30, expected_rework_secs: 20, total_expected_secs: 165 },
                  cost: { per_pass_cash_micro_usd: 200000, incremental_cash_micro_usd: 224000, subscription_opportunity_micro_usd: 0, auto_objective_micro_usd: 389000 },
                },
                not_chosen_reason: "higher incremental cash spend ($0.2240 vs $0.0000)",
              },
            ],
            rejected: [
              {
                candidate_id: "p-cool@n1",
                preset_id: "p-cool",
                node_name: "n1",
                summary: "preset cooling until 999999 ms",
              },
            ],
          },
        },
      },
      replay: {
        "subscription-first": {
          policy: "subscription-first",
          sample_coverage: {
            total_records: 4,
            judged_records: 3,
            infra_fault_excluded: 1,
            evaluable_records: 4,
            same_choice_records: 2,
            switched_choice_records: 2,
            coverage_bps: 10000,
          },
          baseline_observed: {
            judged_count: 3,
            first_pass_count: 2,
            first_pass_bps: 6667,
            delivery_time_quantiles: { count: 4, p50_secs: 200, p90_secs: 400, p95_secs: 450 },
            total_incremental_cash_micro_usd: 500000,
            measured_spend_count: 4,
          },
          router_matched_observed: {
            judged_count: 2,
            first_pass_count: 2,
            first_pass_bps: 10000,
            delivery_time_quantiles: { count: 2, p50_secs: 180, p90_secs: 200, p95_secs: 200 },
            total_incremental_cash_micro_usd: 100000,
            measured_spend_count: 2,
          },
          counterfactual_estimates: {
            disclaimer: "Counterfactual estimates only; never observed outcomes.",
            switched_count: 2,
            estimated_switched_first_pass_bps: 9000,
            estimated_switched_delivery_quantiles: { count: 2, p50_secs: 180, p90_secs: 190, p95_secs: 190 },
            estimated_switched_incremental_cash_micro_usd: 0,
            estimated_switched_opportunity_micro_usd: 165000,
            counterfactual_share_bps: 5000,
          },
        },
      },
    },
  });

  const decision = catalog.resourceRouting?.decisions.l2["subscription-first"];
  assert.ok(decision);
  assert.equal(decision.selected?.preset_id, "p-sub");
  assert.equal(decision.selected?.quota_status, "unknown");
  assert.equal(decision.selected?.billing_mode, "subscription");
  assert.equal(decision.alternatives.length, 1);
  assert.equal(decision.rejected.length, 1);
  assert.equal(formatMicroUsd(82_500), "$0.0825");
  assert.equal(formatBpsPercent(9_000), "90.0%");

  const replay = catalog.resourceRouting?.replay["subscription-first"];
  assert.ok(replay);
  assert.equal(replay.coverage.infra_fault_excluded, 1);
  assert.equal(replay.router_matched_observed.first_pass_bps, 10_000);
  assert.equal(replay.counterfactual_estimates.switched_count, 2);
  assert.equal(replay.counterfactual_estimates.counterfactual_share_bps, 5_000);
});
