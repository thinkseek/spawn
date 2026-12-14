// Compatibility entrypoint for docs/ui-blueprint.md; triage contract folded
// into ./home.test.ts.
import assert from "node:assert/strict";
import { test } from "node:test";
import { shellQuoteArg, judgeCommand, TRIAGE_CLI_VERDICT, initialTriageState } from "../src/triage.ts";

test("triage entrypoint CLI grammar and initial state", () => {
  assert.equal(shellQuoteArg("a b"), "'a b'");
  assert.equal(judgeCommand("alert:1", "right"), "spawn alert judge alert:1 right");
  assert.equal(TRIAGE_CLI_VERDICT.right, "right");
  assert.ok(initialTriageState);
});
