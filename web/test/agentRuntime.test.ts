// Compatibility entrypoint kept because docs/ui-blueprint.md links to this
// path. The folded contract now lives in ./runtime.test.ts; this shim keeps
// the named gate green and exercises the core grammar.
import assert from "node:assert/strict";
import { test } from "node:test";
import { classifyTokenRole } from "../src/token.ts";
import { validateTerminalAddress, normalizeKeyChord } from "../src/agentRuntime.ts";

test("agentRuntime entrypoint core contracts", () => {
  assert.equal(validateTerminalAddress("n252/t7"), true);
  assert.equal(validateTerminalAddress("a/b/c"), false);
  assert.equal(normalizeKeyChord("Control+Shift+Tab"), "ctrl+shift+tab");
  assert.equal(classifyTokenRole("admin-master").kind, "operator");
});
