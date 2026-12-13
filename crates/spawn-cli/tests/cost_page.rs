//! The cost page's words (objective 060): web/src/cost.ts's `costView` and
//! `perLanding` under node alone (type stripping, no bundler), as the page
//! reads `/api/cost`. The test file is written here, not under web/test:
//! the gate keeps web/ outside web/src protected. It needs `node` only.

use std::path::Path;
use std::process::Command;

const TEST: &str = r##"
import assert from "node:assert/strict";
import { test } from "node:test";
import { pathToFileURL } from "node:url";

const { costView, coverageView, perLanding, reconciliationView } = await import(pathToFileURL(process.env.COST_TS).href);

const tokens = { input: 0, output: 0, cache_write: 0, cache_read: 0 };
const answer = {
  window: "24h",
  since_ms: 0,
  until_ms: 1,
  total: { usd: 0.66, tokens, unpriced_tokens: 0 },
  landed: 2,
  usd_per_landing: 0.33,
  models: [],
  missions: [
    { mission: 1, usd: 0.51, tokens, unpriced_tokens: 0, landed: 1, usd_per_landing: 0.51 },
    { mission: 2, usd: 0.15, tokens, unpriced_tokens: 0, landed: 1, usd_per_landing: 0.15 },
    { mission: 3, usd: 0.02, tokens, unpriced_tokens: 0, landed: 0, usd_per_landing: null },
  ],
  tasks: [{ task: 7, mission: 1, usd: 0.45, tokens, unpriced_tokens: 0 }],
  agents: [],
  executions: [],
  counted_since_ms: null,
};

const recordedTokens = { input: 1_000_000, output: 0, cache_write: 0, cache_read: 0 };
const coverage = {
  total: 17,
  collected: 1,
  collected_unpriced: 1,
  not_provided: 12,
  collection_failed: 3,
  with_usage: 2,
  missing: 15,
  unpriced: 1,
  model_mismatch: 2,
  retried: 1,
  reasons: { unsupported: 5, unknown: 4, no_execution: 3, failed: 3 },
  outcomes: { completed: 14, failed: 1, cancelled: 1, fallback_local: 1 },
  listed: 17,
  truncated: false,
  executions: [
    {
      execution: "exec_agent-728-usage-priced",
      job: "agent-728-usage-priced",
      node: "n252",
      node_version: "0.1.25",
      engine: "claude",
      requested_model: "claude-opus-5-5",
      reported_models: ["claude-sonnet-4-5"],
      model_mismatch: true,
      task: 42,
      mission: 1,
      queued_at_ms: 1,
      ended_at_ms: 2,
      outcome: "completed",
      attempts: 1,
      coverage: "collected",
      reason: null,
      messages: 1,
      tokens: recordedTokens,
      unpriced_tokens: 0,
      estimate_usd: 3.0,
    },
    {
      execution: "exec_agent-728-usage-unpriced",
      job: "agent-728-usage-unpriced",
      node: "n252",
      node_version: "0.1.25",
      engine: "claude",
      requested_model: "claude-opus-5-5",
      reported_models: ["vendor/unknown-x"],
      model_mismatch: true,
      task: 42,
      mission: 1,
      queued_at_ms: 1,
      ended_at_ms: 2,
      outcome: "completed",
      attempts: 1,
      coverage: "collected_unpriced",
      reason: null,
      messages: 1,
      tokens: recordedTokens,
      unpriced_tokens: 1_000_000,
      estimate_usd: 0,
    },
    {
      execution: "exec_agent-728-screen-00",
      job: "agent-728-screen-00",
      node: "n252",
      node_version: "0.1.25",
      engine: "claude",
      requested_model: null,
      reported_models: [],
      model_mismatch: null,
      task: 42,
      mission: 1,
      queued_at_ms: 1,
      ended_at_ms: 2,
      outcome: "completed",
      attempts: 1,
      coverage: "not_provided",
      reason: "unsupported",
      messages: 0,
      tokens,
      unpriced_tokens: 0,
      estimate_usd: null,
    },
  ],
};

test("the window's line: dollars per landing and how many landed", () => {
  assert.equal(costView(answer).per_landing, "$0.33 per landing (2 landed)");
});

test("no landing in the window says so, with no figure", () => {
  assert.equal(costView({ ...answer, landed: 0, usd_per_landing: null }).per_landing, "no landing in the window");
  assert.equal(costView(null).per_landing, "no landing in the window");
  const { landed: _l, usd_per_landing: _u, ...older } = answer;
  assert.equal(costView(older).per_landing, "no landing in the window");
});

test("each mission's row carries its own dollars per landing", () => {
  const view = costView(answer);
  assert.deepEqual(
    view.missions.map((row) => [row.key, row.usd, row.per_landing]),
    [
      ["#1", "$0.51", "$0.51 per landing (1 landed)"],
      ["#2", "$0.15", "$0.15 per landing (1 landed)"],
      ["#3", "$0.02", "no landing in the window"],
    ],
  );
  assert.equal(view.tasks[0].per_landing, undefined, "a task's line is no landing's");
});

test("the dollars read as formatUsd says them: grouped, never $0.00 for a cost", () => {
  assert.equal(perLanding({ landed: 1209, usd_per_landing: 1234.5678 }), "$1,234.57 per landing (1,209 landed)");
  assert.equal(perLanding({ landed: 3, usd_per_landing: 0.001 }), "<$0.01 per landing (3 landed)");
  assert.equal(perLanding({ landed: 2, usd_per_landing: 0 }), "$0.00 per landing (2 landed)");
});

test("coverage says 2 of 17 have usage and why the 15 missing have none", () => {
  const view = coverageView({ ...answer, coverage });
  assert.equal(view.headline, "2 of 17 executions have usage (12%)");
  assert.equal(
    view.detail,
    "15 missing: 5 unsupported, 4 reason unknown, 3 no execution record, 3 run failed",
  );
  assert.equal(
    view.outcomes,
    "14 completed · 1 failed · 1 cancelled · 1 fell back locally · 1 retried · 2 model mismatches",
  );
  assert.deepEqual(view.columns, {
    status: "Coverage",
    usage: "In-plan usage",
    estimate: "Price-table estimate",
    paid: "Actual paid",
  });
  assert.equal(view.rows.length, 3);
});

test("a job's recorded, unpriced and missing use read apart; paid is never zero", () => {
  const rows = coverageView({ ...answer, coverage }).rows;
  const [priced, unpriced, missing] = rows;
  assert.equal(priced.statusText, "recorded");
  assert.equal(priced.usageText, "1.0M");
  assert.equal(priced.estimateText, "$3.00");
  assert.equal(priced.paidText, "unknown (no receipt)");
  assert.equal(priced.mismatchText, "model mismatch: requested claude-opus-5-5, reported claude-sonnet-4-5");

  assert.equal(unpriced.statusText, "recorded, unpriced");
  assert.equal(unpriced.estimateText, "unpriced", "never $0.00 for unpriced use");
  assert.equal(unpriced.unpricedText, "+ 1,000,000 tokens unpriced");

  assert.equal(missing.statusText, "not provided");
  assert.equal(missing.reasonText, "unsupported (no native usage to read)");
  assert.equal(missing.usageText, "—");
  assert.equal(missing.estimateText, "—", "a missing usage is not $0.00");
  assert.equal(missing.paidText, "unknown (no receipt)");
});

test("an answer without coverage is no jobs, not a zero cost", () => {
  const view = coverageView(answer);
  assert.equal(view.total, 0);
  assert.equal(view.withUsage, 0);
  assert.equal(view.missing, 0);
  assert.equal(view.headline, "0 of 0 executions have usage (0%)");
  assert.deepEqual(view.rows, []);
  assert.equal(view.truncated, false);
});

test("coverage words follow the page's locale", () => {
  const view = coverageView({ ...answer, coverage }, "zh");
  assert.equal(view.headline, "共 17 次执行，2 次有用量（12%）");
  assert.equal(view.detail, "缺失 15：5 不支持、4 原因未知、3 无执行记录、3 运行失败");
  assert.equal(view.rows[2].statusText, "未提供");
  assert.equal(view.rows[2].reasonText, "不支持（无法读取原生用量）");
  assert.equal(view.rows[0].paidText, "未知（无回执）");
});

test("reconciliationView renders model attestation, bill delta, and unreconciled states without zeroing missing actuals", () => {
  const missing = reconciliationView({
    ...answer,
    reconciliation: {
      watermark: { event_id: 1, as_of_ms: 10 },
      allocation_basis: "estimated_usd",
      summary: {
        status: "unreconciled_missing_fx",
        estimated_usd: 3,
        actual_usd: null,
        delta_usd: null,
        delta_pct: null,
        unreconciled_reasons: ["missing_fx:EUR"],
        bill_documents: 1,
        model_mismatches: 1,
        attested_executions: 0,
        potential_duplicate_charges: 1,
      },
      documents: [
        {
          source: "csv",
          document_id: "inv-1",
          currency: "EUR",
          period_start_ms: 0,
          period_end_ms: 10,
          ingested_at_ms: 10,
          lines: 1,
          actual_amount: 10,
          actual_usd: null,
          estimated_usd: 3,
          delta_usd: null,
          status: "unreconciled_missing_fx",
          unreconciled_reason: "missing_fx:EUR",
        },
      ],
      total: 1,
      listed: 1,
      truncated: false,
      executions: [
        {
          execution: "exec_1",
          task_id: 7,
          mission_id: 1,
          agent: "a1",
          attempts: 2,
          outcome: "completed",
          requested_model: "claude-opus-5-5",
          reported_model: "relay-model",
          reported_models: ["relay-model"],
          attested_model: null,
          attestation_kind: null,
          attestation_ref: null,
          model_mismatch: true,
          grading_excluded: true,
          usage_sources: ["claude"],
          usage_status: "collected",
          missing_reason: null,
          estimated_usd: 3,
          tokens,
          unpriced_tokens: 0,
          allocated_actual_usd: null,
          delta_usd: null,
          reconciliation_status: "unreconciled_missing_fx",
          potential_duplicate_charge: true,
          duplicate_charge_reason: "timeout_possible_charge_retry",
          duplicate_charge_chain: ["exec_0", "exec_1"],
        },
      ],
    },
  });
  assert.equal(missing.reconciled, false);
  assert.equal(missing.status_label, "Unreconciled (missing FX)");
  assert.equal(missing.estimated, "$3.00");
  assert.equal(missing.actual, "—");
  assert.equal(missing.delta, "—");
  assert.equal(missing.executions[0].attested_model, "—");
  assert.equal(missing.executions[0].model_mismatch, true);
  assert.equal(missing.executions[0].potential_duplicate_charge, true);
});
"##;

#[test]
fn the_cost_page_says_what_a_landing_cost() {
    let cost_ts = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../web/src/cost.ts");
    let cost_ts = cost_ts.canonicalize().expect("web/src/cost.ts");
    let dir = std::env::temp_dir().join(format!("spawn-cost-page-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("a directory of its own");
    let test = dir.join("cost.test.mjs");
    std::fs::write(&test, TEST).expect("write the test");
    let run = Command::new("node")
        .arg("--test")
        .arg(&test)
        .env("COST_TS", &cost_ts)
        .output();
    let _ = std::fs::remove_dir_all(&dir);
    let output = match run {
        Ok(output) => output,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            eprintln!("node is not installed; the cost page's test is skipped");
            return;
        }
        Err(error) => panic!("run node: {error}"),
    };
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}
