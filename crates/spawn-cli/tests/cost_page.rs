//! The cost page's words (objective 060): web/src/cost.ts's `costView`,
//! `coverageView`, `perLanding`, and `reconciliationView` under node alone.

use std::path::Path;
use std::process::Command;

const TEST: &str = r##"
import assert from "node:assert/strict";
import { test } from "node:test";
import { pathToFileURL } from "node:url";

const { costView, coverageView, perLanding, reconciliationView } = await import(pathToFileURL(process.env.COST_TS).href);
const tokens = { input: 0, output: 0, cache_write: 0, cache_read: 0 };
const recTokens = { ...tokens, input: 1_000_000 };
const answer = {
  window: "24h", since_ms: 0, until_ms: 1, total: { usd: 0.66, tokens, unpriced_tokens: 0 },
  landed: 2, usd_per_landing: 0.33, models: [], agents: [], executions: [], counted_since_ms: null,
  missions: [
    { mission: 1, usd: 0.51, tokens, unpriced_tokens: 0, landed: 1, usd_per_landing: 0.51 },
    { mission: 2, usd: 0.15, tokens, unpriced_tokens: 0, landed: 1, usd_per_landing: 0.15 },
    { mission: 3, usd: 0.02, tokens, unpriced_tokens: 0, landed: 0, usd_per_landing: null },
  ],
  tasks: [{ task: 7, mission: 1, usd: 0.45, tokens, unpriced_tokens: 0 }],
};
const mkExec = (job, extra) => ({
  execution: `exec_${job}`, job, node: "n252", node_version: "0.1.25", engine: "claude",
  requested_model: "claude-opus-5-5", reported_models: [], model_mismatch: true, task: 42, mission: 1,
  queued_at_ms: 1, ended_at_ms: 2, outcome: "completed", attempts: 1, reason: null, messages: 1,
  tokens: recTokens, unpriced_tokens: 0, ...extra,
});
const coverage = {
  total: 17, collected: 1, collected_unpriced: 1, not_provided: 12, collection_failed: 3,
  with_usage: 2, missing: 15, unpriced: 1, model_mismatch: 2, retried: 1, listed: 17, truncated: false,
  reasons: { unsupported: 5, unknown: 4, no_execution: 3, failed: 3 },
  outcomes: { completed: 14, failed: 1, cancelled: 1, fallback_local: 1 },
  executions: [
    mkExec("agent-728-usage-priced", { reported_models: ["claude-sonnet-4-5"], coverage: "collected", estimate_usd: 3.0 }),
    mkExec("agent-728-usage-unpriced", { reported_models: ["vendor/unknown-x"], coverage: "collected_unpriced", unpriced_tokens: 1_000_000, estimate_usd: 0 }),
    mkExec("agent-728-screen-00", { requested_model: null, model_mismatch: null, coverage: "not_provided", reason: "unsupported", messages: 0, tokens, estimate_usd: null }),
  ],
};

test("costView and perLanding format window, mission rows, and edge cases", () => {
  assert.equal(costView(answer).per_landing, "$0.33 per landing (2 landed)");
  const { landed: _l, usd_per_landing: _u, ...older } = answer;
  for (const inp of [{ ...answer, landed: 0, usd_per_landing: null }, null, older]) {
    assert.equal(costView(inp).per_landing, "no landing in the window");
  }
  const view = costView(answer);
  assert.deepEqual(view.missions.map((r) => [r.key, r.usd, r.per_landing]), [
    ["#1", "$0.51", "$0.51 per landing (1 landed)"],
    ["#2", "$0.15", "$0.15 per landing (1 landed)"],
    ["#3", "$0.02", "no landing in the window"],
  ]);
  assert.equal(view.tasks[0].per_landing, undefined);
  for (const [inp, want] of [
    [{ landed: 1209, usd_per_landing: 1234.5678 }, "$1,234.57 per landing (1,209 landed)"],
    [{ landed: 3, usd_per_landing: 0.001 }, "<$0.01 per landing (3 landed)"],
    [{ landed: 2, usd_per_landing: 0 }, "$0.00 per landing (2 landed)"],
  ]) assert.equal(perLanding(inp), want);
});

test("coverageView renders en/zh copy, missing reasons, and empty fallback", () => {
  const view = coverageView({ ...answer, coverage });
  assert.equal(view.headline, "2 of 17 executions have usage (12%)");
  assert.equal(view.detail, "15 missing: 5 unsupported, 4 reason unknown, 3 no execution record, 3 run failed");
  assert.equal(view.outcomes, "14 completed · 1 failed · 1 cancelled · 1 fell back locally · 1 retried · 2 model mismatches");
  assert.deepEqual(view.columns, { status: "Coverage", usage: "In-plan usage", estimate: "Price-table estimate", paid: "Actual paid" });
  const [priced, unpriced, missing] = view.rows;
  assert.deepEqual([priced.statusText, priced.usageText, priced.estimateText, priced.paidText, priced.mismatchText],
    ["recorded", "1.0M", "$3.00", "unknown (no receipt)", "model mismatch: requested claude-opus-5-5, reported claude-sonnet-4-5"]);
  assert.deepEqual([unpriced.statusText, unpriced.estimateText, unpriced.unpricedText],
    ["recorded, unpriced", "unpriced", "+ 1,000,000 tokens unpriced"]);
  assert.deepEqual([missing.statusText, missing.reasonText, missing.usageText, missing.estimateText, missing.paidText],
    ["not provided", "unsupported (no native usage to read)", "—", "—", "unknown (no receipt)"]);

  const empty = coverageView(answer);
  assert.deepEqual([empty.total, empty.withUsage, empty.missing, empty.headline, empty.rows, empty.truncated],
    [0, 0, 0, "0 of 0 executions have usage (0%)", [], false]);

  const zh = coverageView({ ...answer, coverage }, "zh");
  assert.deepEqual([zh.headline, zh.detail, zh.rows[2].statusText, zh.rows[2].reasonText, zh.rows[0].paidText], [
    "共 17 次执行，2 次有用量（12%）", "缺失 15：5 不支持、4 原因未知、3 无执行记录、3 运行失败",
    "未提供", "不支持（无法读取原生用量）", "未知（无回执）",
  ]);
});

test("reconciliationView renders model attestation, bill delta, and unreconciled states", () => {
  const missing = reconciliationView({
    ...answer,
    reconciliation: {
      watermark: { event_id: 1, as_of_ms: 10 }, allocation_basis: "estimated_usd", total: 1, listed: 1, truncated: false,
      summary: { status: "unreconciled_missing_fx", estimated_usd: 3, actual_usd: null, delta_usd: null, delta_pct: null, unreconciled_reasons: ["missing_fx:EUR"], bill_documents: 1, model_mismatches: 1, attested_executions: 0, potential_duplicate_charges: 1 },
      documents: [{ source: "csv", document_id: "inv-1", currency: "EUR", period_start_ms: 0, period_end_ms: 10, ingested_at_ms: 10, lines: 1, actual_amount: 10, actual_usd: null, estimated_usd: 3, delta_usd: null, status: "unreconciled_missing_fx", unreconciled_reason: "missing_fx:EUR" }],
      executions: [{ execution: "exec_1", task_id: 7, mission_id: 1, agent: "a1", attempts: 2, outcome: "completed", requested_model: "claude-opus-5-5", reported_model: "relay-model", reported_models: ["relay-model"], attested_model: null, attestation_kind: null, attestation_ref: null, model_mismatch: true, grading_excluded: true, usage_sources: ["claude"], usage_status: "collected", missing_reason: null, estimated_usd: 3, tokens, unpriced_tokens: 0, allocated_actual_usd: null, delta_usd: null, reconciliation_status: "unreconciled_missing_fx", potential_duplicate_charge: true, duplicate_charge_reason: "timeout_possible_charge_retry", duplicate_charge_chain: ["exec_0", "exec_1"] }],
    },
  });
  assert.deepEqual([missing.reconciled, missing.status_label, missing.estimated, missing.actual, missing.delta, missing.executions[0].attested_model, missing.executions[0].model_mismatch, missing.executions[0].potential_duplicate_charge],
    [false, "Unreconciled (missing FX)", "$3.00", "—", "—", "—", true, true]);
});
"##;

#[test]
fn the_cost_page_says_what_a_landing_cost() {
    let cost_ts = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../web/src/cost.ts")
        .canonicalize()
        .expect("web/src/cost.ts");
    let dir = std::env::temp_dir().join(format!("spawn-cost-page-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let test = dir.join("cost.test.mjs");
    std::fs::write(&test, TEST).unwrap();
    let run = Command::new("node")
        .arg("--test")
        .arg(&test)
        .env("COST_TS", &cost_ts)
        .output();
    let _ = std::fs::remove_dir_all(&dir);
    let output = match run {
        Ok(o) => o,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
        Err(e) => panic!("run node: {e}"),
    };
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}
