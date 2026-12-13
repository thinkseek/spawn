// #729: the task detail's remote-job line reads the ledger's own lease,
// retry and dead-letter facts. These tests pin the three states the home
// page and the detail page must agree on: a beating lease is work in
// progress, an expired lease is a stall, and a dead letter with no successor
// needs recovery.

import assert from "node:assert/strict";
import { test } from "node:test";

import { remoteJobRunning, remoteJobStalled, remoteJobWords, taskRemoteLine } from "../src/taskRemote.ts";
import type { TaskRemote, TaskRemoteJob } from "../src/missions.ts";

const NOW = 1_800_000_000_000;

function job(overrides: Partial<TaskRemoteJob> = {}): TaskRemoteJob {
  return {
    job: "job_1",
    state: "leased",
    attempts: 1,
    max_attempts: 2,
    node: "node-a",
    enqueued_at_ms: NOW - 3_600_000,
    leased_at_ms: NOW - 600_000,
    lease_expires_ms: NOW + 120_000,
    grace_until_ms: null,
    queue_deadline_ms: null,
    finished_at_ms: null,
    timeout_ms: 7_200_000,
    ...overrides,
  };
}

test("a beating lease inside its wall clock is running; an expired or over-time lease is not", () => {
  assert.equal(remoteJobRunning(job(), NOW), true);
  assert.equal(remoteJobStalled(job(), NOW), false);
  assert.equal(remoteJobRunning(job({ lease_expires_ms: NOW }), NOW), false);
  assert.equal(remoteJobStalled(job({ lease_expires_ms: NOW }), NOW), true);
  assert.equal(
    remoteJobRunning(job({ leased_at_ms: NOW - 7_200_000, timeout_ms: 7_200_000 }), NOW),
    false,
  );
  // A queued retry is not a stall before its deadline and is after it.
  const queued = job({ state: "queued", leased_at_ms: null, lease_expires_ms: null, queue_deadline_ms: NOW + 1 });
  assert.equal(remoteJobStalled(queued, NOW), false);
  assert.equal(remoteJobStalled({ ...queued, queue_deadline_ms: NOW - 1 }, NOW), true);
});

test("the words name the node, the lease and the recovery need", () => {
  const running = remoteJobWords(job(), "en", NOW);
  assert.match(running.text, /running on node-a/);
  assert.equal(running.tone, "success");

  const expired = remoteJobWords(job({ lease_expires_ms: NOW - 60_000 }), "en", NOW);
  assert.match(expired.text, /lease expired with no result · node-a/);
  assert.equal(expired.tone, "warning");

  const dead = remoteJobWords(
    job({ state: "dead_letter", lease_expires_ms: null, leased_at_ms: null, finished_at_ms: NOW - 10_000 }),
    "en",
    NOW,
  );
  assert.match(dead.text, /dead-lettered, no successor plan · node-a · recover/);
  assert.equal(dead.tone, "warning");
  assert.match(remoteJobWords(job({ state: "queued" }), "zh", NOW).text, /重试已排队/);
});

test("a reported task's line follows its gate; a dead letter is chosen over a running job", () => {
  const remote: TaskRemote = {
    agent: job({ job: "job_agent", state: "completed" }),
    gate: job({ job: "job_gate", state: "leased" }),
  };
  const reported = taskRemoteLine(remote, NOW, "en", "reported");
  assert.match(reported?.text ?? "", /remote job running on node-a/);

  const dead: TaskRemote = {
    agent: job({ state: "dead_letter", lease_expires_ms: null }),
    gate: job({ job: "job_gate", state: "leased" }),
  };
  assert.match(taskRemoteLine(dead, NOW, "en", "delivered")?.text ?? "", /dead-lettered/);
  assert.equal(taskRemoteLine(null, NOW, "en", "delivered"), null);
});
