import assert from "node:assert/strict";
import { test } from "node:test";

import { parseRawTranscript } from "../src/rawTranscript.ts";

test("parseRawTranscript extracts Claude, Codex, and PA turns cleanly", () => {
  const sample = [
    JSON.stringify({
      type: "user",
      timestamp: "2026-12-22T14:00:00Z",
      message: { role: "user", content: "Inspect raw session archive" },
    }),
    JSON.stringify({
      type: "assistant",
      message: {
        role: "assistant",
        content: [
          { type: "thinking", thinking: "Let me check schema.sql first" },
          { type: "tool_use", name: "read_file", input: { path: "schema.sql" } },
          { type: "text", text: "All 2,002 sessions are encrypted in R2." },
        ],
      },
    }),
    JSON.stringify({
      type: "response_item",
      payload: {
        type: "message",
        role: "assistant",
        content: [{ type: "output_text", text: "Codex reply verbatim" }],
      },
    }),
    JSON.stringify({
      type: "response_item",
      payload: { type: "function_call", name: "shell", arguments: '{"cmd":"ls"}' },
    }),
    JSON.stringify({ role: "user", text: "PA prompt verbatim" }),
  ].join("\n");

  const parsed = parseRawTranscript(sample);
  assert.equal(parsed.totalLines, 5);
  assert.equal(parsed.parsedJsonLines, 5);
  assert.equal(parsed.items.length, 7);
  assert.deepEqual(
    parsed.items.map((i) => i.role),
    ["user", "thinking", "tool", "assistant", "assistant", "tool", "user"],
  );
  assert.equal(parsed.items[0]!.text, "Inspect raw session archive");
  assert.equal(parsed.items[3]!.text, "All 2,002 sessions are encrypted in R2.");
  assert.equal(parsed.items[4]!.text, "Codex reply verbatim");
  assert.equal(parsed.items[6]!.text, "PA prompt verbatim");
});
