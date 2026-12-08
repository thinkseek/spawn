import { test } from "node:test";
import assert from "node:assert/strict";

import type { HomeActionItem } from "../src/homeModel.ts";
import type { RsiTaskDetail } from "../src/rsi.ts";
import {
  CAUSAL_STAGE_ORDER,
  CAUSAL_STAGE_WORDS,
  CAUSAL_STATUS_WORDS,
  boundExcerpt,
  chainFromAlertAction,
  chainFromTaskDetail,
  classifyCausalStatus,
  extractEmbeddedSha,
  extractScenarioName,
  extractVerdictWords,
  shortSha,
  verdictTone,
} from "../src/causalTrace.ts";

// `judgeCommand` lives in triage.ts (the state-machine/CLI module).
import { judgeCommand } from "../src/triage.ts";

const SHA40 = "abcdef1234567890abcdef1234567890abcdef12";
const BASE40 = "0123456789abcdef0123456789abcdef01234567";

function gate(overrides: Partial<RsiTaskDetail["gates"][number]> = {}): RsiTaskDetail["gates"][number] {
  return {
    verdict: "rejected",
    reason: null,
    metric: null,
    candidate: null,
    at_ms: 1_000,
    log: null,
    ...overrides,
  };
}

function taskDetail(overrides: Partial<RsiTaskDetail> = {}): RsiTaskDetail {
  return {
    id: 42,
    mission_id: 7,
    kind: "objective",
    agent_id: "agent_w1",
    session_id: "session_worker_w1_7",
    state: "accepted",
    revisions: 3,
    objective: 11,
    candidate: SHA40,
    base: BASE40,
    metric: "tests",
    scenario: "nightly-e2e",
    brief: "brief",
    review_note: null,
    created_by: "integrator",
    created_at_ms: 1_700_000_000_000,
    delivered_at_ms: 1_700_000_001_000,
    updated_at_ms: 1_700_000_002_000,
    report: "## Report\n\nAll checks ran.",
    gate_log: null,
    gates: [gate({ at_ms: 1_700_000_001_000, reason: "first red", log: "round 1 failure" })],
    ...overrides,
  };
}

function alertItem(overrides: Partial<HomeActionItem> = {}): HomeActionItem {
  return {
    key: "alert:command_failed:123",
    tone: "act",
    since_ms: 1_700_000_000_000,
    session_id: "session_worker_w1_7",
    agent_id: "agent_w1",
    subject: {
      kind: "alert",
      alert_key: "command_failed:123",
      alert_kind: "command_failed",
      subject: "worker command failed",
      text: "command `cargo test` exited 1",
    },
    capability: { kind: "read_only", command: "spawn alert judge command_failed:123 right" },
    ...overrides,
  };
}

test("shortSha collapses full and short hex and passes identifiers through", () => {
  assert.equal(shortSha(SHA40), "abcdef1");
  assert.equal(shortSha(SHA40.toUpperCase()), "abcdef1");
  assert.equal(shortSha("abc1234"), "abc1234");
  assert.equal(shortSha("deadbeefcafe", 8), "deadbeef");
  assert.equal(shortSha("main"), "main");
  assert.equal(shortSha(""), null);
  assert.equal(shortSha("   "), null);
  assert.equal(shortSha(null), null);
  assert.equal(shortSha(undefined), null);
  const long = "x".repeat(60);
  assert.equal(shortSha(long), `${"x".repeat(7)}…`);
});

test("boundExcerpt caps by code point, normalizes CRLF and flags truncation", () => {
  assert.deepEqual(boundExcerpt(null, 10), { text: "", truncated: false });
  assert.deepEqual(boundExcerpt("short", 280), { text: "short", truncated: false });
  const crlf = "a\r\nb\r\nc";
  assert.equal(boundExcerpt(crlf, 100).text, "a\nb\nc");
  const ascii = "abcdefghij";
  const cut = boundExcerpt(ascii, 4);
  assert.equal(cut.truncated, true);
  assert.equal(cut.text, "abcd…");
  // Emoji are code points, not UTF-16 units: 3 emoji + cap 2 keeps 2 whole.
  const emoji = "😀😁😂";
  const emojiCut = boundExcerpt(emoji, 2);
  assert.equal(emojiCut.text, "😀😁…");
  assert.equal(Array.from(emojiCut.text.replace("…", "")).length, 2);
  // Invalid limits fall back to the default preview cap.
  const big = "z".repeat(1_000);
  assert.equal(boundExcerpt(big, 0).truncated, true);
  assert.equal(boundExcerpt(big, Number.NaN).truncated, true);
});

test("verdictTone maps the Rust gate vocabulary to semantic tones", () => {
  assert.equal(verdictTone("accepted"), "ok");
  assert.equal(verdictTone("REJECTED"), "bad");
  assert.equal(verdictTone("rejected"), "bad");
  assert.equal(verdictTone("host_fault"), "info");
  assert.equal(verdictTone("aborted"), "muted");
  assert.equal(verdictTone("conflict"), "warn");
  assert.equal(verdictTone("incompatible"), "warn");
  assert.equal(verdictTone("no_room"), "warn");
  assert.equal(verdictTone("stale"), "warn");
  assert.equal(verdictTone("something_new"), "muted");
  assert.equal(verdictTone(null), "muted");
});

test("classifyCausalStatus pins the four-badge decision table", () => {
  // owner_judged wins over any failure history.
  assert.equal(classifyCausalStatus({ ownerJudged: true, gateVerdicts: ["rejected", "rejected"] }), "owner_judged");
  assert.equal(classifyCausalStatus({ taskState: "landed", gateVerdicts: ["accepted"] }), "owner_judged");
  assert.equal(classifyCausalStatus({ taskState: "landed", gateVerdicts: ["rejected", "accepted"] }), "owner_judged");

  // A single hard rejection on the active line is main_red.
  assert.equal(classifyCausalStatus({ taskState: "accepted", gateVerdicts: ["rejected"] }), "main_red");
  assert.equal(classifyCausalStatus({ alertKind: "scenario_red" }), "main_red");
  assert.equal(classifyCausalStatus({ alertKind: "source_main_red" }), "main_red");
  assert.equal(classifyCausalStatus({ alertKind: "command_failed" }), "main_red");
  assert.equal(classifyCausalStatus({ alertKind: "deploy_failed" }), "main_red");
  assert.equal(classifyCausalStatus({ alertKind: "some_new_failure" }), "main_red");

  // Repeated, transient or retry-then-accepted patterns are flaky.
  assert.equal(classifyCausalStatus({ gateVerdicts: ["rejected", "rejected"] }), "flaky");
  assert.equal(classifyCausalStatus({ gateVerdicts: ["rejected", "host_fault"] }), "flaky");
  assert.equal(classifyCausalStatus({ gateVerdicts: ["host_fault"] }), "flaky");
  assert.equal(classifyCausalStatus({ gateVerdicts: ["aborted"] }), "flaky");
  assert.equal(classifyCausalStatus({ gateVerdicts: ["rejected", "accepted"] }), "flaky");
  assert.equal(classifyCausalStatus({ alertKind: "disk_low" }), "flaky");
  assert.equal(classifyCausalStatus({ alertKind: "judge_down" }), "flaky");
  assert.equal(classifyCausalStatus({ alertKind: "postgres_crash" }), "flaky");

  // Conflict families and halt/hold alerts are holding.
  for (const verdict of ["conflict", "incompatible", "stale", "no_room"]) {
    assert.equal(classifyCausalStatus({ gateVerdicts: [verdict] }), "holding", verdict);
  }
  assert.equal(classifyCausalStatus({ alertKind: "mission_halted" }), "holding");
  assert.equal(classifyCausalStatus({ alertKind: "gate_base_disagrees" }), "holding");
  assert.equal(classifyCausalStatus({ alertKind: "source_away" }), "holding");
  // The streak is a sustained owner stall; the `/host/` flaky regex must
  // not classify the backstop alert as a transient host blip.
  assert.equal(classifyCausalStatus({ alertKind: "host_fault_streak" }), "holding");
  assert.equal(classifyCausalStatus({ taskState: "cancelled" }), "holding");

  // Unknown/unclassifiable stays in the owner queue, never a false green.
  assert.equal(classifyCausalStatus({}), "holding");
  assert.equal(classifyCausalStatus({ alertKind: "brand_new_kind" }), "holding");
});

test("chainFromTaskDetail builds the canonical four-stage chain for a main red", () => {
  const chain = chainFromTaskDetail(taskDetail());
  assert.equal(chain.source, "task");
  assert.equal(chain.sourceKey, "task-42");
  assert.equal(chain.status, "main_red");
  assert.equal(chain.sessionId, "session_worker_w1_7");
  assert.deepEqual(chain.nodes.map((node) => node.stage), [...CAUSAL_STAGE_ORDER]);
  assert.equal(chain.nodes.length, 4);

  const [commit, checkpoint, report, scenario] = chain.nodes;
  assert.equal(commit.title, "abcdef1");
  assert.equal(commit.detail, SHA40);
  assert.equal(commit.tone, "ok");
  assert.match(commit.meta ?? "", /base 0123456/);

  assert.equal(checkpoint.title, "rejected");
  assert.equal(checkpoint.tone, "bad");
  assert.equal(checkpoint.meta, "first red");
  assert.equal(checkpoint.excerpt, "round 1 failure");
  assert.deepEqual(checkpoint.jump, { target: "gate_log", gateAtMs: 1_700_000_001_000 });

  assert.equal(report.title, "#3");
  assert.equal(report.detail, "## Report\n\nAll checks ran.");
  assert.equal(report.tone, "ok");

  assert.equal(scenario.title, "nightly-e2e");
  assert.equal(scenario.detail, "nightly-e2e");
  assert.equal(scenario.tone, "bad");
  assert.equal(scenario.excerpt, "round 1 failure");
  assert.equal(scenario.jump?.target, "gate_log");
  assert.equal(scenario.jump?.gateAtMs, 1_700_000_001_000);
});

test("chainFromTaskDetail marks retry/transient histories flaky and landed chains judged", () => {
  const flaky = chainFromTaskDetail(
    taskDetail({
      state: "accepted",
      gates: [
        gate({ at_ms: 1, verdict: "rejected", reason: "flaky timeout", log: "timeout" }),
        gate({ at_ms: 2, verdict: "host_fault", reason: "host 503", log: "host fault" }),
      ],
    }),
  );
  assert.equal(flaky.status, "flaky");
  // The failing-scenario node anchors on the last rejection (round 1), not
  // the newer host_fault checkpoint.
  const scenario = flaky.nodes[3];
  assert.equal(scenario.tone, "bad");
  assert.equal(scenario.jump?.gateAtMs, 1);
  const checkpoint = flaky.nodes[1];
  assert.equal(checkpoint.title, "host_fault");
  assert.equal(checkpoint.tone, "info");
  assert.equal(checkpoint.jump?.gateAtMs, 2);

  const landed = chainFromTaskDetail(
    taskDetail({
      state: "landed",
      gates: [gate({ at_ms: 9, verdict: "accepted", reason: "scenario passed", log: "ok" })],
    }),
  );
  assert.equal(landed.status, "owner_judged");
  assert.equal(landed.nodes[1].tone, "ok");
  assert.equal(landed.nodes[3].tone, "ok");
});

test("chainFromTaskDetail tolerates a task with no gates and no texts", () => {
  const chain = chainFromTaskDetail(taskDetail({ gates: [], report: null, candidate: null, base: null, scenario: null }));
  assert.equal(chain.status, "holding");
  const [commit, checkpoint, report, scenario] = chain.nodes;
  assert.equal(commit.title, "—");
  assert.equal(commit.tone, "muted");
  assert.equal(checkpoint.title, "—");
  assert.equal(checkpoint.excerpt, null);
  assert.equal(checkpoint.jump, null);
  assert.equal(report.title, "#3");
  assert.equal(report.excerpt, null);
  assert.equal(scenario.title, "—");
  assert.equal(scenario.jump?.target, "session_trace");
  assert.equal(scenario.jump?.sessionId, "session_worker_w1_7");
});

test("long gate logs get bounded previews with an expanded cap", () => {
  const longLog = "L".repeat(9_000);
  const chain = chainFromTaskDetail(taskDetail({ gates: [gate({ log: longLog })] }));
  const checkpoint = chain.nodes[1];
  assert.equal(checkpoint.excerptTruncated, true);
  assert.ok((checkpoint.excerpt ?? "").length <= 281);
  assert.ok((checkpoint.excerptExpanded ?? "").length <= 6_001);
  assert.equal(checkpoint.excerpt?.endsWith("…"), true);
  assert.equal(checkpoint.excerptExpanded?.endsWith("…"), true);
});

test("alert extraction finds embedded SHAs, verdict words and scenario names", () => {
  assert.equal(extractEmbeddedSha(`see commit ${SHA40} now`), SHA40);
  assert.equal(extractEmbeddedSha("short abc1234 here"), "abc1234");
  // A 13-digit millisecond timestamp is not a SHA.
  assert.equal(extractEmbeddedSha("at 1793724858000 disk low"), null);
  // An all-digit 10-token is an id/timestamp, not a hex SHA.
  assert.equal(extractEmbeddedSha("id 1700000000"), null);
  assert.deepEqual(extractVerdictWords("gate was REJECTED then rejected again; conflict"), ["rejected", "conflict"]);
  assert.equal(extractScenarioName("scenario=nightly-e2e failed"), "nightly-e2e");
  assert.equal(extractScenarioName("scenario: api/auth flow"), "api/auth");
  assert.equal(extractScenarioName("nothing here"), null);

  const chain = chainFromAlertAction(
    alertItem({
      subject: {
        kind: "alert",
        alert_key: "command_failed:123",
        alert_kind: "command_failed",
        subject: "worker command failed",
        text: "commit abc1234: gate verdict rejected; scenario=nightly-e2e",
      },
    }),
  );
  assert.ok(chain);
  assert.equal(chain?.source, "alert");
  assert.equal(chain?.sourceKey, "command_failed:123");
  assert.equal(chain?.status, "main_red");
  assert.deepEqual(chain?.nodes.map((node) => node.stage), [...CAUSAL_STAGE_ORDER]);
  assert.equal(chain?.nodes[0].title, "abc1234");
  assert.equal(chain?.nodes[0].detail, "abc1234");
  assert.equal(chain?.nodes[1].title, "rejected");
  assert.equal(chain?.nodes[3].title, "nightly-e2e");
  assert.equal(chain?.nodes[3].jump?.target, "session_trace");
  assert.equal(chain?.nodes[3].jump?.sessionId, "session_worker_w1_7");
});

test("alert chains classify infrastructure kinds as flaky and stay thin without evidence", () => {
  const disk = chainFromAlertAction(
    alertItem({
      key: "alert:disk_low:1793724858000",
      session_id: null,
      subject: {
        kind: "alert",
        alert_key: "disk_low:1793724858000",
        alert_kind: "disk_low",
        subject: "disk /data01 low",
        text: "usage 97% at 1793724858000",
      },
    }),
  );
  assert.ok(disk);
  assert.equal(disk?.status, "flaky");
  assert.equal(disk?.nodes[0].title, "—");
  assert.equal(disk?.nodes[0].meta, "disk_low");
  assert.equal(disk?.nodes[1].title, "—");
  assert.equal(disk?.nodes[3].tone, "info");
  assert.equal(disk?.nodes[3].jump, null);

  const halted = chainFromAlertAction(
    alertItem({
      subject: {
        kind: "alert",
        alert_key: "mission_halted:5:91",
        alert_kind: "mission_halted",
        subject: "mission 5 halted",
        text: "three rejections in a row",
      },
    }),
  );
  assert.equal(halted?.status, "holding");
});

test("chainFromAlertAction returns null for non-alert action subjects", () => {
  const mission = alertItem({
    key: "mission:5",
    subject: { kind: "mission_halted", mission_id: 5, mission_name: "M5", reason: "x", gone: [] },
    capability: { kind: "resume_mission", mission: 5, halt: 3 },
  });
  assert.equal(chainFromAlertAction(mission), null);
});

test("every status and stage has complete bilingual words", () => {
  for (const status of ["owner_judged", "holding", "main_red", "flaky"] as const) {
    const words = CAUSAL_STATUS_WORDS[status];
    assert.ok(words.zh.length > 0 && words.en.length > 0, status);
  }
  for (const stage of CAUSAL_STAGE_ORDER) {
    const words = { commit: "提交", checkpoint: "检查点", report_revision: "报告修订", failing_scenario: "失败场景" }[stage];
    assert.equal(CAUSAL_STAGE_WORDS[stage].zh, words);
    assert.ok(CAUSAL_STAGE_WORDS[stage].en.length > 0);
  }
});

test("the triage CLI command maps wrong to the exact CLI verdict false", () => {
  assert.equal(judgeCommand("command_failed:123", "right"), "spawn alert judge command_failed:123 right");
  assert.equal(judgeCommand("mission_halted:5:91", "wrong"), "spawn alert judge mission_halted:5:91 false");
});

// R2 P1-4: candidate-scoped causal attribution. A task detail can carry
// gates from an earlier candidate round plus gates for the current one; the
// chain must never leak the old candidate's logs into the current story.
const SHA_A = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const SHA_B = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

test("P1-4 scopes the chain to the current candidate and hides stale logs", () => {
  const chain = chainFromTaskDetail(
    taskDetail({
      state: "accepted",
      candidate: SHA_B,
      base: BASE40,
      scenario: "candidate-b-scenario",
      gate_log: "STALE A top-level log",
      gates: [
        gate({
          at_ms: 1_700_000_001_000,
          verdict: "rejected",
          reason: "A round red",
          candidate: SHA_A,
          log: "secret-A log from the old candidate",
        }),
        gate({
          at_ms: 1_700_000_002_000,
          verdict: "accepted",
          reason: "B meta reason",
          candidate: SHA_B,
          log: "B accepted log",
        }),
      ],
    }),
  );

  // The current candidate is B: the commit node names the B SHA.
  assert.equal(chain.status, "holding");
  assert.notEqual(chain.status, "flaky");
  assert.notEqual(chain.status, "main_red");
  const [commit, checkpoint, report, scenario] = chain.nodes;
  assert.equal(commit.detail, SHA_B);
  assert.equal(commit.title, "bbbbbbb");

  // The checkpoint is the newest B gate (accepted), with B's own log/reason.
  assert.equal(checkpoint.title, "accepted");
  assert.equal(checkpoint.meta, "B meta reason");
  assert.equal(checkpoint.excerpt, "B accepted log");
  assert.equal(checkpoint.jump?.gateAtMs, 1_700_000_002_000);

  // The scenario node anchors on the same B log decision.
  assert.equal(scenario.excerpt, "B accepted log");
  assert.equal(scenario.jump?.target, "gate_log");
  assert.equal(scenario.jump?.gateAtMs, 1_700_000_002_000);

  // Neither the old candidate's inline log nor the stale top-level log may
  // appear anywhere in the serialized chain.
  const json = JSON.stringify(chain);
  assert.ok(!json.includes("secret-A"));
  assert.ok(!json.includes("STALE A"));
  assert.ok(json.includes("B accepted log"));
});

test("P1-4 an empty scoped attempt renders pending with no stale task gate_log", () => {
  const chain = chainFromTaskDetail(
    taskDetail({
      state: "accepted",
      candidate: SHA_B,
      scenario: null,
      gate_log: "stale-A-log from candidate A",
      gates: [
        gate({
          at_ms: 1_700_000_001_000,
          verdict: "rejected",
          reason: "A round red",
          candidate: SHA_A,
          log: "secret-A log",
        }),
      ],
    }),
  );

  assert.equal(chain.status, "holding");
  const [commit, checkpoint, , scenario] = chain.nodes;
  assert.equal(commit.detail, SHA_B);
  assert.equal(commit.title, "bbbbbbb");
  // No gate belongs to B: the checkpoint is the pending dash, no excerpt.
  assert.equal(checkpoint.title, "—");
  assert.equal(checkpoint.excerpt, null);
  assert.equal(checkpoint.jump, null);
  // The stale top-level log is suppressed too: muted empty scenario excerpt.
  assert.equal(scenario.excerpt, null);
  assert.equal(scenario.tone, "muted");
  // With no scoped log the jump falls back to the session trace (the task's
  // session is still known), never to the stale gate_log.
  assert.equal(scenario.jump?.target, "session_trace");
  assert.equal(scenario.jump?.sessionId, "session_worker_w1_7");
  assert.ok(!("gateAtMs" in (scenario.jump ?? {})));

  const json = JSON.stringify(chain);
  assert.ok(!json.includes("stale-A-log"));
  assert.ok(!json.includes("secret-A"));
});

test("P1-4 rejection-then-acceptance for the SAME candidate is flaky", () => {
  const chain = chainFromTaskDetail(
    taskDetail({
      state: "accepted",
      candidate: SHA_B,
      gates: [
        gate({
          at_ms: 1_700_000_001_000,
          verdict: "rejected",
          reason: "first B attempt red",
          candidate: SHA_B,
          log: "B rejection log",
        }),
        gate({
          at_ms: 1_700_000_002_000,
          verdict: "accepted",
          reason: "retry passed",
          candidate: SHA_B,
          log: "B accepted log",
        }),
      ],
    }),
  );

  assert.equal(chain.status, "flaky");
  const [commit, checkpoint, , scenario] = chain.nodes;
  assert.equal(commit.detail, SHA_B);
  // Checkpoint is the newest (accepted) gate of the same candidate.
  assert.equal(checkpoint.title, "accepted");
  assert.equal(checkpoint.excerpt, "B accepted log");
  // The scenario anchors the last rejection of THIS candidate round.
  assert.equal(scenario.excerpt, "B rejection log");
  assert.equal(scenario.tone, "bad");
  assert.equal(scenario.jump?.gateAtMs, 1_700_000_001_000);
});

test("P1-5 a judged alert chain resolves owner_judged for any non-blank verdict", () => {
  const judgedRight = chainFromAlertAction(
    alertItem({
      subject: {
        kind: "alert",
        alert_key: "drill_failed:7",
        alert_kind: "drill_failed",
        subject: "drill failed",
        text: "gate verdict rejected twice before recovery",
        verdict: "right",
      },
    }),
  );
  assert.ok(judgedRight);
  assert.equal(judgedRight?.status, "owner_judged");

  const judgedFalse = chainFromAlertAction(
    alertItem({
      subject: {
        kind: "alert",
        alert_key: "drill_failed:8",
        alert_kind: "drill_failed",
        subject: "drill failed",
        text: "gate verdict rejected",
        verdict: "false",
      },
    }),
  );
  assert.equal(judgedFalse?.status, "owner_judged");

  // A whitespace-only verdict is treated as unjudged (the Rust boundary
  // filters blank verdicts to None): the red evidence still classifies.
  const blankVerdict = chainFromAlertAction(
    alertItem({
      subject: {
        kind: "alert",
        alert_key: "drill_failed:9",
        alert_kind: "drill_failed",
        subject: "drill failed",
        text: "gate verdict rejected",
        verdict: "   ",
      },
    }),
  );
  assert.equal(blankVerdict?.status, "main_red");
});

// R3 P1-3: the Rust detail endpoint coalesces `gate_log =
// coalesce(p_record ->> 'log', gate_log)`, so a logless accepted Candidate B
// row still carries Candidate A's red text in the top-level column. The chain
// must source excerpts ONLY from each scoped gate row's own inline log once
// any gates[] rows exist; B's logless acceptance must render muted/pending and
// its scenario jump must fall back to the session trace, never gate_log.
test("R3 P1-3 a logless accepted Candidate B must not inherit Candidate A's retained gate_log", () => {
  const chain = chainFromTaskDetail(
    taskDetail({
      state: "accepted",
      candidate: SHA_B,
      base: BASE40,
      scenario: "candidate-b-accepted",
      gate_log: "A red failure",
      gates: [
        gate({
          at_ms: 1_700_000_001_000,
          verdict: "rejected",
          reason: "candidate A red",
          candidate: SHA_A,
          log: "A red failure",
        }),
        gate({
          at_ms: 1_700_000_002_000,
          verdict: "accepted",
          reason: "candidate B accepted",
          candidate: SHA_B,
          log: null,
        }),
      ],
    }),
  );

  const [commit, checkpoint, report, scenario] = chain.nodes;
  assert.equal(commit.detail, SHA_B);
  assert.equal(commit.title, "bbbbbbb");

  // Checkpoint is B's own accepted row; it has no inline log of its own.
  assert.equal(checkpoint.title, "accepted");
  assert.equal(checkpoint.meta, "candidate B accepted");
  assert.equal(checkpoint.excerpt, null);
  assert.equal(checkpoint.excerptExpanded, null);
  assert.equal(checkpoint.jump, null);

  // The report node is unaffected by gate logs.
  assert.equal(report.title, "#3");

  // The scenario node must not inherit A's coalesced top-level log.
  assert.equal(scenario.excerpt, null);
  assert.equal(scenario.excerptExpanded, null);
  assert.equal(scenario.tone, "ok");
  assert.notEqual(scenario.jump?.target, "gate_log");
  assert.equal(scenario.jump?.target, "session_trace");
  assert.equal(scenario.jump?.sessionId, "session_worker_w1_7");
  assert.ok(!("gateAtMs" in (scenario.jump ?? {})));

  // The old candidate's failure text must not appear anywhere in the chain.
  assert.ok(!JSON.stringify(chain).includes("A red failure"));
});

// R3 P1-3 companion: the legacy shape with NO gate rows still uses the
// top-level gate_log for the scenario node (the coalesced column is the only
// evidence there); the checkpoint node stays a pending dash because it only
// ever renders a per-gate row's own inline log.
test("R3 P1-3 legacy task with no gates still renders the top-level gate_log on the scenario", () => {
  const chain = chainFromTaskDetail(
    taskDetail({
      gates: [],
      candidate: null,
      base: null,
      scenario: "legacy-scenario",
      gate_log: "legacy top-level failure text",
    }),
  );
  const [, checkpoint, , scenario] = chain.nodes;
  assert.equal(checkpoint.title, "—");
  assert.equal(checkpoint.excerpt, null);
  assert.equal(checkpoint.jump, null);
  assert.equal(scenario.excerpt, "legacy top-level failure text");
  assert.equal(scenario.jump?.target, "gate_log");
  assert.equal(scenario.jump?.gateAtMs, null);
});

test("non-gate remote-agent and rewrite-refused alerts stay holding despite rejected/timeout prose", () => {
  const unreported = chainFromAlertAction(
    alertItem({
      key: "alert:remote_agent_unreported:agent-abc-1",
      session_id: null,
      agent_id: null,
      subject: {
        kind: "alert",
        alert_key: "remote_agent_unreported:agent-abc-1",
        alert_kind: "remote_agent_unreported",
        subject: "task #42",
        text: "task #42: its remote agent job agent-abc-1 returned work the task did not take (task 42 refused the report (rejected: its handoff was not sealed: missing .spawn/handoff.json); the work is on the agent's branch at abcdef1): a person decides what the task gets next",
      },
      capability: { kind: "read_only", command: "spawn task restart --id 42 --reason 'remote report refused'" },
    }),
  );
  assert.ok(unreported);
  assert.equal(unreported?.status, "holding");
  assert.equal(unreported?.nodes[1].title, "—");

  for (const [kind, text] of [
    ["remote_agent_dead_letter", "job dead-lettered after timeout"],
    ["remote_queue_admission_blocked", "queued job blocked; earlier attempt rejected"],
    ["rewrite_refused", "writer refused: rejected stale rewrite"],
  ] as const) {
    const chain = chainFromAlertAction(
      alertItem({
        key: `alert:${kind}:1`,
        subject: {
          kind: "alert",
          alert_key: `${kind}:1`,
          alert_kind: kind,
          subject: "task #42",
          text,
        },
      }),
    );
    assert.equal(chain?.status, "holding", `${kind} must classify as holding`);
    assert.equal(chain?.nodes[1].title, "—", `${kind} must not fabricate a gate checkpoint`);
  }

  for (const kind of ["scenario_red", "source_main_red"] as const) {
    const chain = chainFromAlertAction(
      alertItem({
        key: `alert:${kind}:1`,
        subject: {
          kind: "alert",
          alert_key: `${kind}:1`,
          alert_kind: kind,
          subject: "mission #1",
          text: "gate verdict rejected on scenario=nightly-e2e",
        },
      }),
    );
    assert.equal(chain?.status, "main_red", `${kind} remains main_red`);
    assert.equal(chain?.nodes[1].title, "rejected");
  }
});
