import assert from "node:assert/strict";
import { test } from "node:test";

import type { Execution } from "../src/api.ts";
import { executionFields, executionLine } from "../src/executionFacts.ts";

const NOW = Date.now();
const M = 60_000;

function execution(over: Partial<Execution> = {}): Execution {
  return {
    execution_id: "exec_1521",
    engine: "claude",
    started_at_ms: NOW - 90 * M,
    ended_at_ms: null,
    cause: null,
    exit_code: null,
    exit_reported: false,
    duration_ms: null,
    ...over,
  };
}

test("the header line: running, or how it ended", () => {
  assert.deepEqual(executionLine(execution(), NOW), ["claude", "running 1h 30m"]);
  assert.deepEqual(
    executionLine(execution({ ended_at_ms: NOW - M, exit_code: 0, duration_ms: 3 * M, cause: "stopped" }), NOW),
    ["claude", "exited 0", "3m 0s", "stopped"],
  );
});

test("the drawer shows the id and the start as text (rev-f F3), not only on hover", () => {
  const fields = new Map(executionFields(execution(), NOW));
  assert.equal(fields.get("Execution"), "exec_1521");
  assert.match(fields.get("Started") ?? "", /^1h ago · \d\d:\d\d:\d\d$/);
  assert.equal(fields.get("Running"), "1h 30m");
  const ended = new Map(
    executionFields(execution({ ended_at_ms: NOW, exit_code: 2, duration_ms: 90 * M, cause: "lost" }), NOW),
  );
  assert.equal(ended.get("Execution"), "exec_1521");
  assert.equal(ended.get("Duration"), "1h 30m");
  assert.equal(ended.get("Exit"), "2");
  assert.equal(ended.get("Cause"), "lost");
});

test("the header line and the fields read in Chinese when the page is zh", () => {
  assert.deepEqual(executionLine(execution(), NOW, "zh"), ["claude", "运行中 1h 30m"]);
  assert.deepEqual(
    executionLine(execution({ ended_at_ms: NOW - M, exit_code: 0, duration_ms: 3 * M }), NOW, "zh"),
    ["claude", "退出码 0", "3m 0s"],
  );
  const fields = new Map(executionFields(execution(), NOW, "zh"));
  assert.equal(fields.get("执行 ID"), "exec_1521");
  assert.match(fields.get("开始") ?? "", /^1小时前 · \d\d:\d\d:\d\d$/);
  assert.equal(fields.get("已运行"), "1h 30m");
});

test("Issue #383: multi-engine executions and blank engine fallbacks stay neutral", () => {
  for (const engine of ["claude", "agy", "codex", "gemini", "opencode"]) {
    assert.deepEqual(executionLine(execution({ engine }), NOW, "en"), [engine, "running 1h 30m"]);
    assert.deepEqual(executionLine(execution({ engine }), NOW, "zh"), [engine, "运行中 1h 30m"]);
    const fields = new Map(executionFields(execution({ engine }), NOW, "en"));
    assert.equal(fields.get("Engine"), engine);
  }
  for (const blank of ["", "   "]) {
    assert.deepEqual(executionLine(execution({ engine: blank }), NOW, "en"), ["execution", "running 1h 30m"]);
    assert.deepEqual(executionLine(execution({ engine: blank }), NOW, "zh"), ["执行", "运行中 1h 30m"]);
    assert.equal(new Map(executionFields(execution({ engine: blank }), NOW, "en")).get("Engine"), "—");
    assert.equal(new Map(executionFields(execution({ engine: blank }), NOW, "zh")).get("引擎"), "—");
  }
});
